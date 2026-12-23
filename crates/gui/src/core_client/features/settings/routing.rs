//! The Routing section of Model Settings: a pinned bar (filter, Add route), then one card per
//! route. A card says on its closed row what it holds (its candidates), who uses it and what
//! is wrong with it. Save and Discard are for every route with unsaved edits, open or not.

use super::rows::{
    chip, click_row, error_chip, muted_chip, named_combo, named_row, route_chip, warning_chip,
};
use crate::model::model_attributes::{AttributeOptions, Offer, daybreak_label, speed_label};
use crate::model::role_settings::ROLES;
use crate::model::routing_settings::{ModelChoices, RouteCandidate, RoutingSettingsModel};
use crate::panes::core_model_picker::ModelDetails;
use crate::theme::{
    icons,
    text::{medium, muted},
    tokens::*,
    widgets::{
        ghost_icon_button, icon_button, labeled, primary_icon_button, reason_label, surface_frame,
    },
};
use egui::{Margin, vec2};

/// What a route's controls ask of Model Settings.
pub(super) enum RouteAction {
    /// Delete the saved route `key` (after confirmation) or drop the unsaved route.
    Delete(String),
}

#[derive(Default)]
pub(super) struct RoutingUi {
    filter: String,
    /// The route whose name is being typed, and the text typed so far.
    renaming: Option<String>,
    name_text: String,
    focus_name: bool,
    /// The saved route whose deletion waits for its confirmation.
    confirm_delete: Option<String>,
}

impl RoutingUi {
    /// The name field of the route `key` is opened and takes the keyboard.
    pub(super) fn rename_new(&mut self, key: &str) {
        self.renaming = Some(key.to_owned());
        self.name_text = key.to_owned();
        self.focus_name = true;
    }

    /// Takes the name typed for `key` into the draft when its field is still open, so a save
    /// does not leave the placeholder behind.
    ///
    /// # Errors
    /// The typed name is blank or taken.
    pub(super) fn commit_name(
        &mut self,
        model: &mut RoutingSettingsModel,
        key: &str,
    ) -> Result<(), String> {
        if self.renaming.as_deref() != Some(key) {
            return Ok(());
        }
        model
            .set_route_name(key, &self.name_text)
            .map_err(|error| error.to_string())?;
        self.renaming = None;
        Ok(())
    }

    /// The route whose name field is open (typed or not): the key a save takes the name
    /// from, whichever route's card is open.
    pub(super) fn renaming_key(&self) -> Option<&str> {
        self.renaming.as_deref()
    }

    /// The route whose name field holds a name other than the route's own: an edit that is not
    /// in the draft until it is accepted, but is already unsaved.
    pub(super) fn typed_rename(&self) -> Option<&str> {
        self.typed_rename_with_value().map(|(key, _)| key)
    }

    /// Preserve the typed destination so a reread can check it before the field is accepted.
    pub(super) fn typed_rename_with_value(&self) -> Option<(&str, &str)> {
        let key = self.renaming.as_deref()?;
        let name = self.name_text.trim();
        (name != key).then_some((key, name))
    }

    /// Forgets the open name field and delete confirmation, which belong to a profile's routes.
    pub(super) fn reset_edits(&mut self) {
        self.renaming = None;
        self.confirm_delete = None;
    }

    pub(super) fn stop_editing(&mut self, key: &str) {
        if self.renaming.as_deref() == Some(key) {
            self.renaming = None;
        }
        if self.confirm_delete.as_deref() == Some(key) {
            self.confirm_delete = None;
        }
    }
}

/// What one card shows without being opened, computed before the cards borrow the model.
struct RouteInfo {
    key: String,
    name: String,
    /// `profile · model` of each candidate in order, and whether it was added automatically.
    candidates: Vec<(String, bool)>,
    users: Vec<String>,
    implicit_users: Vec<String>,
    mixed: bool,
    dirty: bool,
    new: bool,
    conflicted: bool,
}

/// The name of a role or category as the list shows it, from its address in the settings file.
fn address_label(address: &str) -> String {
    if let Some(role) = ROLES.iter().find(|role| role.address == address) {
        return role.label.to_owned();
    }
    for owner in ["worker", "reviewer"] {
        if let Some(category) = address.strip_prefix(&format!("{owner}.categories.")) {
            let label = ROLES
                .iter()
                .find(|role| role.key == owner)
                .map_or(owner, |role| role.label);
            return format!("{label} / {category}");
        }
    }
    address.to_owned()
}

fn infos(model: &RoutingSettingsModel) -> Vec<RouteInfo> {
    let target = |candidate: &RouteCandidate| {
        let model_id = candidate.model.clone().or_else(|| {
            model
                .providers
                .get(&candidate.profile)
                .map(|profile| profile.default_model.clone())
        });
        match model_id {
            Some(id) if !id.is_empty() => format!("{} · {id}", candidate.profile),
            _ => candidate.profile.clone(),
        }
    };
    // Routes that were never saved come first, the one added last on top.
    let mut new: Vec<&String> = model
        .routes
        .keys()
        .filter(|key| model.route_is_new(key))
        .collect();
    new.sort_by_key(|key| std::cmp::Reverse(model.added.iter().rposition(|added| added == *key)));
    let saved = model.routes.keys().filter(|key| !model.route_is_new(key));
    new.into_iter()
        .chain(saved)
        .map(|key| {
            let candidates = &model.routes[key];
            RouteInfo {
                key: key.clone(),
                name: model.shown_name(key).to_owned(),
                candidates: candidates
                    .iter()
                    .map(|candidate| (target(candidate), candidate.auto))
                    .collect(),
                users: model
                    .explicit_users(key)
                    .iter()
                    .map(|address| address_label(address))
                    .collect(),
                implicit_users: model
                    .implicit_users(key)
                    .iter()
                    .map(|address| address_label(address))
                    .collect(),
                mixed: model.mixes_kinds(candidates),
                dirty: model.route_is_dirty(key),
                new: model.route_is_new(key),
                conflicted: model.conflicted.contains(key),
            }
        })
        .collect()
}

impl RouteInfo {
    fn all_users(&self) -> Vec<String> {
        let mut users = self.users.clone();
        for user in &self.implicit_users {
            if !users.contains(user) {
                users.push(user.clone());
            }
        }
        users
    }

    fn matches(&self, filter: &str) -> bool {
        let filter = filter.trim().to_lowercase();
        filter.is_empty()
            || self.name.to_lowercase().contains(&filter)
            || self.key.to_lowercase().contains(&filter)
            || self
                .candidates
                .iter()
                .any(|(target, _)| target.to_lowercase().contains(&filter))
            || self
                .all_users()
                .iter()
                .any(|user| user.to_lowercase().contains(&filter))
    }
}

/// What the deletion confirmation says. The references listed are those of the settings file
/// shown here; the core also checks the files it includes, so whether it refuses is stated
/// as a condition, never as a fact. The route named is the saved one the deletion is sent for,
/// not a name typed and not yet saved.
fn delete_prompt(info: &RouteInfo) -> String {
    const DROP_INS: &str = "Included settings files are not checked here: the core refuses to delete a route that any role still names explicitly (unknown route).";
    let target = if info.new { &info.name } else { &info.key };
    let renamed = if !info.new && info.name != info.key {
        format!(" (the unsaved name {} is not used)", info.name)
    } else {
        String::new()
    };
    let head = format!("Delete route {target}?{renamed}");
    if !info.users.is_empty() {
        format!(
            "{head} In the settings file, {} name it explicitly: if the effective settings (included files counted) still do, the core refuses to delete it (unknown route). Point them at another route first.",
            info.users.join(", ")
        )
    } else if !info.implicit_users.is_empty() {
        format!(
            "{head} In the settings file no role names it explicitly, but {} reach it by their own name and will have no route. {DROP_INS}",
            info.implicit_users.join(", ")
        )
    } else {
        format!("{head} In the settings file nothing uses it. {DROP_INS}")
    }
}

/// Draws the section into the body of the modal, which is `height` tall: the bar stays where
/// it is and the cards scroll under it.
pub(super) fn routing_body(
    ui: &mut egui::Ui,
    model: &mut RoutingSettingsModel,
    state: &mut RoutingUi,
    height: f32,
    details: &ModelDetails,
    editable: bool,
) -> Option<RouteAction> {
    let mut action = None;
    ui.spacing_mut().item_spacing = vec2(SP_2, SP_2);
    let infos = infos(model);
    let unused = infos
        .iter()
        .filter(|info| info.all_users().is_empty())
        .count();
    let mut add = false;
    ui.horizontal(|ui| {
        let filter = ui.add(
            egui::TextEdit::singleline(&mut state.filter)
                .hint_text(icons::with_icon(icons::MAGNIFYING_GLASS, "Filter routes"))
                .desired_width(240.0)
                .background_color(palette().INPUT),
        );
        filter.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Filter routes")
        });
        let routes = if infos.len() == 1 { "route" } else { "routes" };
        let summary = if unused == 0 {
            format!("{} {routes}", infos.len())
        } else {
            format!("{} {routes} · {unused} unused", infos.len())
        };
        ui.label(muted(summary));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            add = ui
                .add_enabled_ui(editable, |ui| {
                    primary_icon_button(ui, icons::PLUS, "Add route")
                })
                .inner
                .clicked();
        });
    });
    if add {
        let key = model.add_draft_route();
        state.rename_new(&key);
        state.filter.clear();
    }
    for message in [&model.validation_error, &model.conflict]
        .into_iter()
        .flatten()
    {
        reason_label(ui, palette().ERROR_FG, message);
    }
    let used = ui.min_rect().height();
    let scroll_height = (height - used - SP_2).max(ROW_DENSE * 3.0);
    egui::ScrollArea::vertical()
        .id_salt("routing-cards")
        .auto_shrink([false, false])
        .max_height(scroll_height)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(SP_2, SP_2);
            if model.routes_empty && infos.is_empty() {
                no_routes(ui, model);
            }
            let shown: Vec<_> = infos
                .iter()
                .filter(|info| info.matches(&state.filter))
                .collect();
            if shown.is_empty() && !infos.is_empty() {
                ui.label(muted("No route matches the filter."));
            }
            for info in shown {
                if let Some(next) = card(ui, model, state, info, (editable, details)) {
                    action = Some(next);
                }
            }
        });
    action
}

fn no_routes(ui: &mut egui::Ui, model: &RoutingSettingsModel) {
    surface_frame(palette().WARNING_SURFACE).show(ui, |ui| {
        let message = if model.profile_names.is_empty() {
            "No provider profiles and no routes: logical models cannot resolve."
        } else {
            "No routes configured. Logical models without an explicit route fail when used. Add a route for each role or custom name."
        };
        ui.colored_label(palette().WARNING_FG, message);
    });
}

fn card(
    ui: &mut egui::Ui,
    model: &mut RoutingSettingsModel,
    state: &mut RoutingUi,
    info: &RouteInfo,
    (editable, details): (bool, &ModelDetails),
) -> Option<RouteAction> {
    let open = model.selected.as_deref() == Some(info.key.as_str());
    let mut action = None;
    let mut toggle = false;
    egui::Frame::new()
        .fill(palette().SURFACE)
        .stroke(egui::Stroke::new(
            1.0,
            if open {
                palette().ACCENT
            } else {
                palette().BORDER
            },
        ))
        .corner_radius(egui::CornerRadius::same(R_MD))
        .inner_margin(Margin::symmetric(SP_2 as i8, SP_1 as i8))
        .show(ui, |ui| {
            ui.push_id(&info.key, |ui| {
                let response = click_row(
                    ui,
                    ROW_DENSE + SP_1,
                    false,
                    |ui| closed_row_left(ui, info, open),
                    |ui| {
                        if !editable {
                            ui.disable();
                        }
                        action = row_right(ui, model, state, info, open);
                    },
                );
                named_row(&response, &format!("Route {}", info.name));
                toggle = response.clicked();
                if open {
                    ui.add_space(SP_1);
                    if let Some(next) = ui
                        .add_enabled_ui(editable, |ui| card_body(ui, model, state, info, details))
                        .inner
                    {
                        action = Some(next);
                    }
                }
            });
        });
    if toggle {
        model.selected = (!open).then(|| info.key.clone());
        if open && editable {
            state.stop_editing(&info.key);
        }
    }
    action
}

fn closed_row_left(ui: &mut egui::Ui, info: &RouteInfo, open: bool) {
    let caret = if open {
        icons::CARET_DOWN
    } else {
        icons::CARET_RIGHT
    };
    ui.label(egui::RichText::new(caret).color(palette().TEXT_MUTED));
    ui.label(medium(&info.name).color(palette().TEXT));
    if open {
        return;
    }
    for (index, (target, auto)) in info.candidates.iter().enumerate() {
        if index > 0 {
            ui.label(egui::RichText::new(icons::ARROW_RIGHT).color(palette().TEXT_MUTED));
        }
        route_chip(
            ui,
            format!(
                "{} {target}{}",
                index + 1,
                if *auto { " · auto" } else { "" }
            ),
        );
    }
}

/// The right end of a route's row: what is wrong or unsaved, who uses it, and for the open
/// one the rename and delete icons (drawn right to left, so these come first).
fn row_right(
    ui: &mut egui::Ui,
    model: &RoutingSettingsModel,
    state: &mut RoutingUi,
    info: &RouteInfo,
    open: bool,
) -> Option<RouteAction> {
    let mut action = None;
    if open {
        let delete = ui
            .add_enabled_ui(!model.route_is_unconfirmed(&info.key), |ui| {
                icon_button(ui, icons::TRASH, &format!("Delete route {}", info.name))
            })
            .inner
            .on_disabled_hover_text("Discard the unconfirmed edits before deleting this route.");
        if delete.clicked() {
            if info.new {
                action = Some(RouteAction::Delete(info.key.clone()));
            } else {
                state.confirm_delete = Some(info.key.clone());
            }
        }
        if state.renaming.as_deref() != Some(info.key.as_str())
            && icon_button(
                ui,
                icons::PENCIL_SIMPLE,
                &format!("Rename route {}", info.name),
            )
            .clicked()
        {
            state.renaming = Some(info.key.clone());
            state.name_text.clone_from(&info.name);
            state.focus_name = true;
        }
    }
    if info.conflicted {
        error_chip(ui, "Changed elsewhere");
    } else if info.new {
        chip(ui, "New", palette().INFO, palette().UNREAD_SURFACE);
    } else if info.dirty {
        warning_chip(ui, "Unsaved");
    }
    if info.mixed {
        error_chip(
            ui,
            format!("{} Mixes chat and image models", icons::WARNING),
        );
    }
    let users = info.all_users();
    if users.is_empty() {
        muted_chip(ui, "Unused");
    } else {
        // Drawn from the right: the count of those not named comes first.
        if users.len() > 2 {
            muted_chip(ui, format!("+{}", users.len() - 2));
        }
        for user in users.iter().take(2).rev() {
            route_chip(ui, user);
        }
    }
    action
}

fn card_body(
    ui: &mut egui::Ui,
    model: &mut RoutingSettingsModel,
    state: &mut RoutingUi,
    info: &RouteInfo,
    details: &ModelDetails,
) -> Option<RouteAction> {
    let mut action = None;
    if state.renaming.as_deref() == Some(info.key.as_str()) {
        name_editor(ui, model, state, info);
    }
    if info.conflicted {
        reason_label(
            ui,
            palette().ERROR_FG,
            "This route was changed elsewhere while it had unsaved edits, so it is not saved over the newer one. Discard (which discards every unsaved route) to use the saved one.",
        );
    }
    if info.mixed {
        reason_label(
            ui,
            palette().ERROR_FG,
            "This route mixes chat and image generation models; keep one model kind per route.",
        );
    }
    let typed_name = if state.renaming.as_deref() == Some(info.key.as_str()) {
        state.name_text.trim()
    } else {
        info.name.as_str()
    };
    if typed_name != info.key && !info.implicit_users.is_empty() {
        reason_label(
            ui,
            palette().WARNING_FG,
            format!(
                "Renaming leaves implicit role-name lookups unrouted: {}. Assign them explicitly in Agent Roles to keep them working.",
                info.implicit_users.join(", ")
            ),
        );
    }
    if state.confirm_delete.as_deref() == Some(info.key.as_str())
        && model.route_is_unconfirmed(&info.key)
    {
        state.confirm_delete = None;
    }
    if state.confirm_delete.as_deref() == Some(info.key.as_str()) {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(palette().WARNING_FG, delete_prompt(info));
            if ui.button("Delete route").clicked() {
                state.confirm_delete = None;
                action = Some(RouteAction::Delete(info.key.clone()));
            }
            if ui.button("Cancel").clicked() {
                state.confirm_delete = None;
            }
        });
    }
    candidates(ui, model, info, details);
    action
}

fn name_editor(
    ui: &mut egui::Ui,
    model: &mut RoutingSettingsModel,
    state: &mut RoutingUi,
    info: &RouteInfo,
) {
    ui.horizontal(|ui| {
        let response = ui.add(
            egui::TextEdit::singleline(&mut state.name_text)
                .desired_width(240.0)
                .background_color(palette().INPUT),
        );
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Logical model name")
        });
        if state.focus_name {
            // Focused with the whole name selected, so typing replaces a placeholder.
            response.request_focus();
            if let Some(mut edit) = egui::TextEdit::load_state(ui.ctx(), response.id) {
                let end = egui::text::CCursor::new(state.name_text.chars().count());
                edit.cursor
                    .set_char_range(Some(egui::text::CCursorRange::two(
                        egui::text::CCursor::new(0),
                        end,
                    )));
                edit.store(ui.ctx(), response.id);
            }
            state.focus_name = false;
        }
        let entered = ui.is_enabled()
            && response.lost_focus()
            && ui.input(|input| input.key_pressed(egui::Key::Enter));
        let accept = icon_button(ui, icons::CHECK, "Accept name").clicked() || entered;
        let cancel = icon_button(ui, icons::X, "Cancel rename").clicked();
        if accept {
            match model.set_route_name(&info.key, &state.name_text) {
                Ok(()) => {
                    model.validation_error = None;
                    state.renaming = None;
                }
                Err(error) => model.validation_error = Some(error.to_string()),
            }
        } else if cancel {
            model.route_name_edits.remove(&info.key);
            model.validation_error = None;
            state.renaming = None;
        }
    });
}

/// The candidates of the open route as a table: order, provider, model, auto, and the arrows
/// that reorder them (the only way to). Under each candidate a row of its speed and Daybreak,
/// from what its own profile and model offer.
fn candidates(
    ui: &mut egui::Ui,
    model: &mut RoutingSettingsModel,
    info: &RouteInfo,
    details: &ModelDetails,
) {
    let key = info.key.as_str();
    let count = model.routes.get(key).map_or(0, Vec::len);
    let choices: Vec<ModelChoices> = (0..count)
        .map(|index| model.model_choices(key, index))
        .collect();
    let options: Vec<AttributeOptions> = model
        .routes
        .get(key)
        .into_iter()
        .flatten()
        .map(|candidate| model.candidate_options(candidate, details))
        .collect();
    let profile_names = model.profile_names.clone();
    let fresh = model.new_candidate(key);
    // The model a candidate runs: its override, else its profile's default.
    let defaults: std::collections::BTreeMap<String, String> = model
        .providers
        .iter()
        .map(|(name, provider)| (name.clone(), provider.default_model.clone()))
        .collect();
    let resolved = |profile: &str, model: &Option<String>| {
        model.clone().or_else(|| defaults.get(profile).cloned())
    };
    let mut refit = None;
    let mut movement = None;
    let mut removal = None;
    let mut duplicate = None;
    let mut retarget = None;
    let mut append = false;
    if let Some(candidates) = model.routes.get_mut(key) {
        egui::Grid::new(("candidates", key))
            .num_columns(5)
            .spacing(vec2(SP_3, SP_2))
            .show(ui, |ui| {
                for heading in ["#", "Provider", "Model", "", "Order"] {
                    ui.label(muted(heading));
                }
                ui.end_row();
                for (index, candidate) in candidates.iter_mut().enumerate() {
                    let name = format!("{} candidate {}", info.name, index + 1);
                    ui.label(muted((index + 1).to_string()));
                    let mut selected = candidate.profile.clone();
                    let combo = egui::ComboBox::from_id_salt(("profile", index))
                        .width(150.0)
                        .selected_text(&candidate.profile)
                        .show_ui(ui, |ui| {
                            for profile in &profile_names {
                                ui.selectable_value(&mut selected, profile.clone(), profile);
                            }
                        });
                    named_combo(&combo.response, &format!("{name} profile"));
                    if selected != candidate.profile {
                        refit = Some((index, selected));
                    }
                    let before = candidate.model.clone();
                    let available = &choices[index];
                    let combo = egui::ComboBox::from_id_salt(("model", index))
                        .width(220.0)
                        .selected_text(candidate.model.as_deref().unwrap_or("(profile default)"))
                        .show_ui(ui, |ui| {
                            if available.profile_default {
                                ui.selectable_value(
                                    &mut candidate.model,
                                    None,
                                    "(profile default)",
                                );
                            }
                            for model_id in &available.models {
                                ui.selectable_value(
                                    &mut candidate.model,
                                    Some(model_id.clone()),
                                    model_id,
                                );
                            }
                        });
                    named_combo(&combo.response, &format!("{name} model override"));
                    // Naming the default model, or going back to the default, is the same model:
                    // only another model the row runs drops its values.
                    if resolved(&candidate.profile, &candidate.model)
                        != resolved(&candidate.profile, &before)
                    {
                        retarget = Some(index);
                    }
                    if candidate.auto {
                        muted_chip(ui, "auto")
                            .on_hover_text("Added automatically for the same models.dev model");
                    } else {
                        ui.label("");
                    }
                    ui.horizontal(|ui| {
                        ui.add_enabled_ui(index > 0, |ui| {
                            if icon_button(
                                ui,
                                icons::ARROW_UP,
                                &format!("Move candidate {} up", index + 1),
                            )
                            .clicked()
                            {
                                movement = Some((index, index - 1));
                            }
                        });
                        ui.add_enabled_ui(index + 1 < count, |ui| {
                            if icon_button(
                                ui,
                                icons::ARROW_DOWN,
                                &format!("Move candidate {} down", index + 1),
                            )
                            .clicked()
                            {
                                movement = Some((index, index + 1));
                            }
                        });
                        if icon_button(ui, icons::TRASH, &format!("Remove candidate {}", index + 1))
                            .clicked()
                        {
                            removal = Some(index);
                        }
                    });
                    ui.end_row();
                    if attribute_row(ui, &name, index, candidate, &options[index]) {
                        duplicate = Some(index);
                    }
                }
            });
        if let Some((from, to)) = movement {
            candidates.swap(from, to);
        }
        if let Some(index) = removal {
            candidates.remove(index);
        }
        if ghost_icon_button(ui, icons::PLUS, "Add candidate").clicked() {
            append = true;
        }
        if append {
            candidates.push(fresh);
        }
    }
    // A row given another model (a copy is a new row) takes only the values that model offers;
    // what it does not, or the list cannot confirm, is not carried over to be saved anew.
    if let Some(index) = retarget {
        model.keep_offered_attributes(key, index, details);
    }
    if let Some(index) = duplicate {
        model.duplicate_candidate(key, index);
        model.keep_offered_attributes(key, index + 1, details);
    }
    if let Some((index, profile)) = refit {
        if model.change_candidate_profile(key, index, &profile) {
            model.keep_offered_attributes(key, index, details);
            model.validation_error = None;
        } else {
            model.validation_error = Some(format!(
                "Profile `{profile}` has no model matching route `{}`; profile change cancelled",
                info.name
            ));
        }
    }
}

/// The row under a candidate, in the candidate's columns: its speed under the provider, its
/// Daybreak under the model, a mark for a saved value that cannot be chosen anew, and the
/// button that repeats the candidate with other values. A value the row's own model does not
/// offer is drawn but cannot be pressed. An axis is drawn only when it has a value to choose or
/// a saved one off the default (kept, with its mark); a candidate with neither axis gets no row
/// at all. Returns whether the candidate is to be repeated.
fn attribute_row(
    ui: &mut egui::Ui,
    name: &str,
    index: usize,
    candidate: &mut RouteCandidate,
    options: &AttributeOptions,
) -> bool {
    let speed = options.speed.has_choice(candidate.speed);
    let daybreak = options.daybreak.has_choice(candidate.daybreak);
    if !speed && !daybreak {
        return false;
    }
    ui.label("");
    if speed {
        ui.horizontal(|ui| {
            segments(
                ui,
                &format!("{name} speed"),
                &options.speed.choices_with_all(candidate.speed),
                &mut candidate.speed,
                speed_label,
            );
        });
    } else {
        ui.label("");
    }
    if daybreak {
        ui.horizontal(|ui| {
            ui.label(muted("Daybreak"));
            segments(
                ui,
                &format!("{name} Daybreak"),
                &options.daybreak.choices_with_all(candidate.daybreak),
                &mut candidate.daybreak,
                daybreak_label,
            );
        });
    } else {
        ui.label("");
    }
    ui.horizontal(|ui| {
        for (value, offer) in [
            (
                speed_label(candidate.speed),
                options.speed.offer(candidate.speed),
            ),
            (
                daybreak_label(candidate.daybreak),
                options.daybreak.offer(candidate.daybreak),
            ),
        ] {
            let (color, words, why) = match offer {
                Some(Offer::Offered) => continue,
                Some(Offer::Unconfirmed) => (
                    palette().WARNING_FG,
                    "unconfirmed",
                    Offer::Unconfirmed.reason().unwrap_or_default(),
                ),
                Some(Offer::NotOffered) => (
                    palette().ERROR_FG,
                    "not offered",
                    Offer::NotOffered.reason().unwrap_or_default(),
                ),
                Some(Offer::NotEnabled) => (
                    palette().WARNING_FG,
                    "not enabled",
                    Offer::NotEnabled.reason().unwrap_or_default(),
                ),
                None => (
                    palette().ERROR_FG,
                    "cannot be sent",
                    "This provider's connection cannot send it",
                ),
            };
            let mark = ui.label(egui::RichText::new(icons::WARNING).color(color));
            labeled(
                mark,
                &format!("{value} {words}: {why}. Kept until you change it."),
            );
        }
    });
    let repeat = icon_button(
        ui,
        icons::COPY,
        &format!("Duplicate candidate {}", index + 1),
    )
    .on_hover_text("Add this model again with other speed or Daybreak (a fallback)")
    .clicked();
    ui.end_row();
    repeat
}

/// One segment per value. The selected value is always pressable (it is what is saved); any
/// other is pressable only when the model offers it.
fn segments<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    name: &str,
    values: &[(T, Option<Offer>)],
    selected: &mut T,
    label: fn(T) -> &'static str,
) {
    ui.spacing_mut().item_spacing.x = 0.0;
    for (value, offer) in values {
        let on = *value == *selected;
        let enabled = on || *offer == Some(Offer::Offered);
        let text = label(*value);
        let response = ui.add_enabled(enabled, egui::Button::selectable(on, text).small());
        let accessible = format!("{name} {text}");
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, enabled, on, &accessible)
        });
        let response = match offer.and_then(Offer::reason) {
            Some(reason) => response.on_disabled_hover_text(reason),
            None if offer.is_none() => {
                response.on_disabled_hover_text("This provider's connection cannot send it")
            }
            None => response,
        };
        if response.clicked() && enabled {
            *selected = *value;
        }
    }
}

/// The deletion confirmation of the route `key`, as its card shows it.
#[cfg(test)]
pub(super) fn delete_prompt_of(model: &RoutingSettingsModel, key: &str) -> String {
    let info = infos(model)
        .into_iter()
        .find(|info| info.key == key)
        .expect("the route is listed");
    delete_prompt(&info)
}

#[cfg(test)]
mod attribute_tests {
    use super::*;
    use crate::model::view_fixture::{candidate, provider, role, route, view};
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };
    use workbench_protocol::model_attributes::{AttributeReach, DaybreakAccess, ModelSpeed};
    use workbench_protocol::namespaces::settings::{
        CapabilityState::{self, Supported, Unsupported},
        ModelCapabilities, ModelKind, ProviderKind, RouteCandidateView,
    };

    struct Routing {
        model: RoutingSettingsModel,
        ui: RoutingUi,
        details: ModelDetails,
    }

    fn caps(id: &str, [fast, ultrafast, blue, red]: [CapabilityState; 4]) -> ModelCapabilities {
        ModelCapabilities {
            id: id.into(),
            display_name: None,
            reasoning_efforts: vec![],
            default_reasoning_effort: None,
            fast,
            ultrafast,
            daybreak_blue: blue,
            daybreak_red: red,
        }
    }

    /// The route `sol` over a Codex profile whose two models the list says different things of:
    /// `two` offers fast and Blue only, `plain` neither, `unread` is not in the list.
    fn screen(candidates: Vec<RouteCandidateView>, listed: bool) -> Harness<'static, Routing> {
        let mut codex = provider(
            "codex",
            ProviderKind::OpenaiCodex,
            "two",
            &[
                ("two", ModelKind::Chat),
                ("plain", ModelKind::Chat),
                ("unread", ModelKind::Chat),
            ],
            false,
        );
        codex.attributes = AttributeReach {
            fast: true,
            catalog: true,
            fast_not_enabled: false,
        };
        let mut model = RoutingSettingsModel::seed_from_view(&view(
            vec![codex],
            vec![route("sol", candidates)],
            vec![role("worker", &["sol"])],
        ));
        model.selected = Some("sol".into());
        let details = if listed {
            [(
                "codex".to_owned(),
                vec![
                    caps("two", [Supported, Unsupported, Supported, Unsupported]),
                    caps(
                        "plain",
                        [Unsupported, Unsupported, Unsupported, Unsupported],
                    ),
                ],
            )]
            .into()
        } else {
            ModelDetails::new()
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(1100.0, 700.0))
            .build_ui_state(
                |ui, state: &mut Routing| {
                    let _ = routing_body(
                        ui,
                        &mut state.model,
                        &mut state.ui,
                        600.0,
                        &state.details,
                        true,
                    );
                },
                Routing {
                    model,
                    ui: RoutingUi::default(),
                    details,
                },
            );
        harness.run_steps(3);
        harness
    }

    fn segment(
        harness: &Harness<'static, Routing>,
        row: usize,
        axis: &str,
        value: &str,
    ) -> (bool, bool) {
        let label = format!("sol candidate {row} {axis} {value}");
        let node = harness.get_by_label(&label);
        let node = node.accesskit_node();
        (
            node.toggled() == Some(egui::accesskit::Toggled::True),
            node.is_disabled(),
        )
    }

    /// Saves what is drawn when `EVORCH_GUI_CAPTURE_DIR` names a directory (for review).
    fn capture(harness: &mut Harness<'static, Routing>, name: &str) {
        if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR") {
            let path = std::path::Path::new(&dir).join(format!("{name}.png"));
            harness.render().unwrap().save(path).unwrap();
        }
    }

    fn with_model(model: &str, speed: ModelSpeed, daybreak: DaybreakAccess) -> RouteCandidateView {
        RouteCandidateView {
            speed,
            daybreak,
            ..candidate("codex", Some(model), ModelKind::Chat)
        }
    }

    // Given: a Codex model the list says offers fast and Blue only
    // Then: its row offers Standard/Fast and Off/Blue; Ultrafast and Red are drawn but cannot be
    //       pressed, and pressing them changes nothing
    #[test]
    fn values_the_model_does_not_offer_cannot_be_chosen() {
        let mut harness = screen(
            vec![with_model("two", ModelSpeed::Standard, DaybreakAccess::Off)],
            true,
        );
        capture(&mut harness, "routing_attribute_row");
        assert_eq!(segment(&harness, 1, "speed", "Fast"), (false, false));
        assert_eq!(segment(&harness, 1, "speed", "Ultrafast"), (false, true));
        assert_eq!(segment(&harness, 1, "Daybreak", "Blue"), (false, false));
        assert_eq!(segment(&harness, 1, "Daybreak", "Red"), (false, true));
        harness
            .get_by_label("sol candidate 1 speed Ultrafast")
            .click();
        harness
            .get_by_label("sol candidate 1 Daybreak Blue")
            .click();
        harness.run_steps(2);
        let saved = &harness.state().model.routes["sol"][0];
        assert_eq!(
            (saved.speed, saved.daybreak),
            (ModelSpeed::Standard, DaybreakAccess::Blue)
        );
    }

    // Given: saved rows whose values the list cannot confirm (it was not read, or does not
    //        name the model)
    // Then: the saved values stay selected and are named as unconfirmed; the others are not
    //       offered until the list confirms them; nothing changes the draft
    #[test]
    fn a_saved_value_the_list_cannot_confirm_is_kept() {
        for listed in [false, true] {
            let harness = screen(
                vec![with_model("unread", ModelSpeed::Fast, DaybreakAccess::Red)],
                listed,
            );
            assert_eq!(segment(&harness, 1, "speed", "Fast"), (true, false));
            assert_eq!(segment(&harness, 1, "speed", "Ultrafast"), (false, true));
            assert_eq!(segment(&harness, 1, "Daybreak", "Red"), (true, false));
            assert_eq!(segment(&harness, 1, "Daybreak", "Blue"), (false, true));
            harness.get_by_label_contains("Fast unconfirmed");
            harness.get_by_label_contains("Red unconfirmed");
            assert!(!harness.state().model.route_is_dirty("sol"));
        }
    }

    /// The route `sol` over candidates that differ in what they can choose: `two` (speed and
    /// Daybreak, from a model list), `plain` (listed with neither), a profile that sends a
    /// service tier only (speed, no Daybreak), and one that sends no attribute.
    fn mixed_screen(candidates: Vec<RouteCandidateView>) -> Harness<'static, Routing> {
        let mut codex = provider(
            "codex",
            ProviderKind::OpenaiCodex,
            "two",
            &[("two", ModelKind::Chat), ("plain", ModelKind::Chat)],
            false,
        );
        codex.attributes = AttributeReach {
            fast: true,
            catalog: true,
            fast_not_enabled: false,
        };
        let mut tier = provider(
            "tier",
            ProviderKind::OpenaiCodex,
            "t",
            &[("t", ModelKind::Chat)],
            false,
        );
        tier.attributes = AttributeReach {
            fast: true,
            catalog: false,
            fast_not_enabled: false,
        };
        let local = provider(
            "local",
            ProviderKind::OpenaiCompatible,
            "m",
            &[("m", ModelKind::Chat)],
            false,
        );
        let mut model = RoutingSettingsModel::seed_from_view(&view(
            vec![codex, tier, local],
            vec![route("sol", candidates)],
            vec![role("worker", &["sol"])],
        ));
        model.selected = Some("sol".into());
        let details = [(
            "codex".to_owned(),
            vec![
                caps("two", [Supported, Unsupported, Supported, Unsupported]),
                caps(
                    "plain",
                    [Unsupported, Unsupported, Unsupported, Unsupported],
                ),
            ],
        )]
        .into();
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(1100.0, 700.0))
            .build_ui_state(
                |ui, state: &mut Routing| {
                    let _ = routing_body(
                        ui,
                        &mut state.model,
                        &mut state.ui,
                        600.0,
                        &state.details,
                        true,
                    );
                },
                Routing {
                    model,
                    ui: RoutingUi::default(),
                    details,
                },
            );
        harness.run_steps(3);
        harness
    }

    fn present(harness: &Harness<'static, Routing>, label: &str) -> bool {
        harness.query_by_label(label).is_some()
    }

    fn left_of(harness: &Harness<'static, Routing>, label: &str) -> f32 {
        harness.get_by_label(label).rect().min.x
    }

    // Given: candidates of a model that lists both axes, one listed with neither, a profile that
    //        sends a speed only, and one that sends nothing
    // Then: a row is drawn only where something can be chosen: an axis without a choice (and a
    //       row without any) is not drawn, with no placeholder text, empty row or Duplicate; a
    //       speed-only row keeps its speed in the column the other rows use
    #[test]
    fn a_row_draws_only_the_axes_that_have_a_choice() {
        let mut harness = mixed_screen(vec![
            candidate("codex", Some("two"), ModelKind::Chat),
            candidate("codex", Some("plain"), ModelKind::Chat),
            candidate("tier", None, ModelKind::Chat),
            candidate("local", None, ModelKind::Chat),
        ]);
        capture(&mut harness, "routing_mixed_attributes");

        assert!(present(&harness, "sol candidate 1 speed Fast"));
        assert!(present(&harness, "sol candidate 1 Daybreak Blue"));
        assert!(present(&harness, "Duplicate candidate 1"));

        for row in [2, 4] {
            for label in [
                format!("sol candidate {row} speed Standard"),
                format!("sol candidate {row} Daybreak Off"),
                format!("Duplicate candidate {row}"),
            ] {
                assert!(!present(&harness, &label), "{label} is drawn");
            }
        }

        assert!(present(&harness, "sol candidate 3 speed Fast"));
        assert!(present(&harness, "Duplicate candidate 3"));
        assert!(!present(&harness, "sol candidate 3 Daybreak Off"));
        assert_eq!(
            left_of(&harness, "sol candidate 3 speed Standard"),
            left_of(&harness, "sol candidate 1 speed Standard")
        );
        assert!(harness.query_by_label_contains("options").is_none());
    }

    // Given: a profile that sends no attribute, with a saved Fast the adapter cannot carry
    // Then: the row is kept (drawn, with its mark and the way back to Standard), and drawing it
    //       does not change the draft
    #[test]
    fn a_saved_value_on_a_profile_without_attributes_keeps_its_row() {
        let mut harness = mixed_screen(vec![RouteCandidateView {
            speed: ModelSpeed::Fast,
            ..candidate("local", None, ModelKind::Chat)
        }]);
        assert_eq!(segment(&harness, 1, "speed", "Fast"), (true, false));
        assert!(!present(&harness, "sol candidate 1 Daybreak Off"));
        harness.get_by_label_contains("Fast cannot be sent");
        assert!(!harness.state().model.route_is_dirty("sol"));
        harness
            .get_by_label("sol candidate 1 speed Standard")
            .click();
        harness.run_steps(2);
        assert_eq!(
            harness.state().model.routes["sol"][0].speed,
            ModelSpeed::Standard
        );
    }

    // Given: a route whose only candidate has nothing to choose
    // Then: nothing is drawn between the candidate and the button that adds the next
    #[test]
    fn a_profile_without_attributes_has_no_attribute_row() {
        let mut harness = mixed_screen(vec![candidate("local", None, ModelKind::Chat)]);
        capture(&mut harness, "routing_no_attributes");
        let candidate_bottom = harness.get_by_label("Remove candidate 1").rect().max.y;
        let add_top = harness.get_by_label("Add candidate").rect().min.y;
        assert!(
            add_top - candidate_bottom < 16.0,
            "{} points are left under the candidate",
            add_top - candidate_bottom
        );
        assert!(!present(&harness, "Duplicate candidate 1"));
    }

    /// The candidates the route would be saved with (what Save routing sends as a `RouteEdit`).
    fn saved(
        harness: &Harness<'static, Routing>,
    ) -> Vec<(Option<String>, ModelSpeed, DaybreakAccess)> {
        let (_, candidates) = harness
            .state()
            .model
            .validated_route("sol")
            .expect("the route can be saved");
        candidates
            .iter()
            .map(|candidate| candidate.to_wire())
            .map(|wire| (wire.model, wire.speed, wire.daybreak))
            .collect()
    }

    fn choose_model(harness: &mut Harness<'static, Routing>, row: usize, model: &str) {
        harness
            .get_by_label(&format!("sol candidate {row} model override"))
            .click();
        harness.run_steps(2);
        harness.get_by_label(model).click();
        harness.run_steps(3);
    }

    // Given: a row of `two` at Fast and Blue, and a saved row of `unread` at Fast (unconfirmed)
    // When: the first row is duplicated and the copy given `plain`, which offers neither; the
    //       rows are then reordered
    // Then: the copy of `two` keeps Fast and Blue (offered by the same model), the row given
    //       `plain` drops them and can be chosen again, nothing unoffered is saved anew, and the
    //       untouched saved row keeps its unconfirmed Fast through every edit and the reorder
    #[test]
    fn another_model_takes_only_the_values_it_offers() {
        let mut harness = screen(
            vec![
                with_model("two", ModelSpeed::Fast, DaybreakAccess::Blue),
                with_model("unread", ModelSpeed::Fast, DaybreakAccess::Off),
            ],
            true,
        );
        harness.get_by_label("Duplicate candidate 1").click();
        harness.run_steps(3);
        let fast_blue = (ModelSpeed::Fast, DaybreakAccess::Blue);
        let unread = (
            Some("unread".to_owned()),
            ModelSpeed::Fast,
            DaybreakAccess::Off,
        );
        let two = (Some("two".to_owned()), fast_blue.0, fast_blue.1);
        assert_eq!(
            saved(&harness),
            vec![two.clone(), two.clone(), unread.clone()]
        );

        choose_model(&mut harness, 2, "plain");
        let plain = (
            Some("plain".to_owned()),
            ModelSpeed::Standard,
            DaybreakAccess::Off,
        );
        assert_eq!(
            saved(&harness),
            vec![two.clone(), plain.clone(), unread.clone()]
        );
        assert!(!present(&harness, "sol candidate 2 speed Fast"));
        assert!(!present(&harness, "sol candidate 2 Daybreak Blue"));

        harness.get_by_label("Move candidate 2 up").click();
        harness.run_steps(3);
        assert_eq!(saved(&harness), vec![plain, two, unread]);
    }

    // Given: a saved row on the profile default (`two`) at Blue, unconfirmed (no list read)
    // When: its model is set to `two` by name, and then back to the profile default
    // Then: both are the same model, so Blue is kept and saved each time
    #[test]
    fn naming_the_default_model_keeps_an_unconfirmed_value() {
        let mut harness = screen(
            vec![RouteCandidateView {
                daybreak: DaybreakAccess::Blue,
                ..candidate("codex", None, ModelKind::Chat)
            }],
            false,
        );
        choose_model(&mut harness, 1, "two");
        assert_eq!(
            saved(&harness),
            vec![(
                Some("two".to_owned()),
                ModelSpeed::Standard,
                DaybreakAccess::Blue
            )]
        );
        choose_model(&mut harness, 1, "(profile default)");
        assert_eq!(
            saved(&harness),
            vec![(None, ModelSpeed::Standard, DaybreakAccess::Blue)]
        );
    }

    /// The route `sol` over a profile named `turbo` of `kind` whose adapter sends a service tier
    /// (fast, no catalog), with the models `plain`, `plain-speed` (its name suggests speed) and
    /// `speedy`. The model list, when read, says `speedy` supports fast, `plain` does not, and
    /// nothing of `plain-speed`.
    fn tier_screen(
        kind: ProviderKind,
        default_model: &str,
        candidates: Vec<RouteCandidateView>,
        listed: bool,
    ) -> Harness<'static, Routing> {
        let mut turbo = provider(
            "turbo",
            kind,
            default_model,
            &[
                ("plain", ModelKind::Chat),
                ("plain-speed", ModelKind::Chat),
                ("speedy", ModelKind::Chat),
            ],
            false,
        );
        turbo.attributes = AttributeReach {
            fast: true,
            catalog: false,
            fast_not_enabled: false,
        };
        let mut model = RoutingSettingsModel::seed_from_view(&view(
            vec![turbo],
            vec![route("sol", candidates)],
            vec![role("worker", &["sol"])],
        ));
        model.selected = Some("sol".into());
        let details = if listed {
            [(
                "turbo".to_owned(),
                vec![
                    caps("speedy", [Supported, Unsupported, Unsupported, Unsupported]),
                    caps("plain", [Unsupported; 4]),
                    caps(
                        "plain-speed",
                        [
                            CapabilityState::Unknown,
                            Unsupported,
                            Unsupported,
                            Unsupported,
                        ],
                    ),
                ],
            )]
            .into()
        } else {
            ModelDetails::new()
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(1100.0, 700.0))
            .build_ui_state(
                |ui, state: &mut Routing| {
                    let _ = routing_body(
                        ui,
                        &mut state.model,
                        &mut state.ui,
                        600.0,
                        &state.details,
                        true,
                    );
                },
                Routing {
                    model,
                    ui: RoutingUi::default(),
                    details,
                },
            );
        harness.run_steps(3);
        harness
    }

    const TIER_KINDS: [ProviderKind; 2] = [ProviderKind::Neuralwatt, ProviderKind::OpencodeGo];

    // Given: a Neuralwatt or OpenCode Go profile under another name than its type, whose adapter
    //        can send Fast, with a model list that is read, not read, silent or negative about a
    //        model (one named like a speed variant included), by default and by override
    // Then: a Standard row offers no Fast (the speed row is not drawn) unless the model's own
    //       list entry supports it: the profile's name, the model's name and the adapter alone
    //       establish nothing
    #[test]
    fn fast_is_offered_for_neuralwatt_and_opencode_go_only_when_the_model_supports_it() {
        for kind in TIER_KINDS {
            for (default_model, model, listed, offered) in [
                ("plain", None, true, false),
                ("plain", Some("plain"), true, false),
                ("plain", Some("plain-speed"), true, false),
                ("plain", Some("speedy"), false, false),
                ("plain", Some("speedy"), true, true),
                ("speedy", None, true, true),
                ("speedy", None, false, false),
                ("speedy", Some("plain"), true, false),
            ] {
                let mut harness = tier_screen(
                    kind,
                    default_model,
                    vec![RouteCandidateView {
                        model: model.map(Into::into),
                        ..candidate("turbo", None, ModelKind::Chat)
                    }],
                    listed,
                );
                let case = format!("{kind:?} {default_model} {model:?} listed={listed}");
                assert_eq!(
                    present(&harness, "sol candidate 1 speed Fast"),
                    offered,
                    "{case}"
                );
                assert_eq!(
                    present(&harness, "sol candidate 1 speed Standard"),
                    offered,
                    "{case}"
                );
                if offered {
                    capture(&mut harness, &format!("routing_fast_offered_{kind:?}"));
                    assert_eq!(
                        segment(&harness, 1, "speed", "Fast"),
                        (false, false),
                        "{case}"
                    );
                } else {
                    capture(&mut harness, &format!("routing_fast_hidden_{kind:?}"));
                }
            }
        }
    }

    // Given: a saved Fast row on a model of these profiles that the list does not support
    // Then: opening the route keeps Fast, shown with its reason, and does not edit the draft;
    //       choosing Standard works, after which Fast cannot be chosen again
    #[test]
    fn a_saved_fast_on_these_profiles_is_kept_and_can_only_be_given_up() {
        for kind in TIER_KINDS {
            for model in ["plain", "plain-speed"] {
                let mut harness = tier_screen(
                    kind,
                    "plain",
                    vec![RouteCandidateView {
                        speed: ModelSpeed::Fast,
                        ..candidate("turbo", Some(model), ModelKind::Chat)
                    }],
                    true,
                );
                capture(&mut harness, &format!("routing_fast_saved_{kind:?}"));
                assert_eq!(segment(&harness, 1, "speed", "Fast"), (true, false));
                assert_eq!(segment(&harness, 1, "speed", "Standard"), (false, false));
                assert!(!harness.state().model.route_is_dirty("sol"));

                harness
                    .get_by_label("sol candidate 1 speed Standard")
                    .click();
                harness.run_steps(3);
                assert_eq!(
                    harness.state().model.routes["sol"][0].speed,
                    ModelSpeed::Standard
                );
                assert!(!present(&harness, "sol candidate 1 speed Fast"));
                assert!(!present(&harness, "sol candidate 1 speed Standard"));
            }
        }
    }

    // Given: a saved Fast row on a model these profiles' list supports
    // When: the row is copied, then given a model the list does not support (or the copy's profile
    //       is changed), with the values kept by `keep_offered_attributes`
    // Then: the copy of the supported model keeps Fast; a row given another model does not
    //       carry Fast over to it
    #[test]
    fn fast_is_not_carried_to_a_model_that_does_not_support_it() {
        for kind in TIER_KINDS {
            let mut harness = tier_screen(
                kind,
                "plain",
                vec![RouteCandidateView {
                    speed: ModelSpeed::Fast,
                    ..candidate("turbo", Some("speedy"), ModelKind::Chat)
                }],
                true,
            );
            let details = harness.state().details.clone();
            let model = &mut harness.state_mut().model;
            model.duplicate_candidate("sol", 0);
            model.keep_offered_attributes("sol", 1, &details);
            let speeds = |model: &RoutingSettingsModel| {
                model.routes["sol"]
                    .iter()
                    .map(|candidate| candidate.speed)
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                speeds(model),
                [ModelSpeed::Fast, ModelSpeed::Fast],
                "{kind:?}"
            );

            model.routes.get_mut("sol").unwrap()[1].model = Some("plain".into());
            model.keep_offered_attributes("sol", 1, &details);
            assert_eq!(
                speeds(model),
                [ModelSpeed::Fast, ModelSpeed::Standard],
                "{kind:?}"
            );
        }
    }

    // Given: a saved Fast on a model these profiles' list does not support, in a route that is not
    //        edited, and another route saved in one batch
    // When: the file is read again, and then the batch's view is adopted
    // Then: the saved Fast is still the route's value and the route is not an edit
    #[test]
    fn a_saved_fast_survives_a_reread_and_the_save_of_another_route() {
        use crate::model::bindings::Bindings;
        for kind in TIER_KINDS {
            let mut turbo = provider("turbo", kind, "plain", &[("plain", ModelKind::Chat)], false);
            turbo.attributes = AttributeReach {
                fast: true,
                catalog: false,
                fast_not_enabled: false,
            };
            let fast_row = RouteCandidateView {
                speed: ModelSpeed::Fast,
                ..candidate("turbo", Some("plain"), ModelKind::Chat)
            };
            let file = |other: usize| {
                view(
                    vec![turbo.clone()],
                    vec![
                        route("sol", vec![fast_row.clone()]),
                        route(
                            "other",
                            vec![candidate("turbo", Some("plain"), ModelKind::Chat); other],
                        ),
                    ],
                    vec![],
                )
            };
            let mut model = RoutingSettingsModel::seed_from_view(&file(1));
            Bindings::new(file(1)).adopt_routing(&mut model, &[], None);
            assert_eq!(model.routes["sol"][0].speed, ModelSpeed::Fast, "{kind:?}");
            assert!(model.dirty_routes().is_empty());

            model.duplicate_candidate("other", 0);
            assert_eq!(model.dirty_routes(), ["other"]);
            Bindings::new(file(2)).adopt_routing(&mut model, &[("other", "other")], None);
            assert_eq!(model.routes["sol"][0].speed, ModelSpeed::Fast, "{kind:?}");
            assert_eq!(model.base_routes["sol"][0].speed, ModelSpeed::Fast);
            assert!(model.dirty_routes().is_empty(), "{kind:?}");
            assert!(model.conflicted.is_empty());
        }
    }

    // Given: an existing route renamed in this draft, while another client saves its target name
    // When: the routing view is reread
    // Then: the existing route is marked conflicted before another save can be attempted
    #[test]
    fn an_existing_route_rename_conflicts_with_a_name_added_elsewhere() {
        use crate::model::bindings::Bindings;

        let original = view(vec![], vec![route("original", vec![])], vec![]);
        let latest = view(
            vec![],
            vec![route("original", vec![]), route("taken", vec![])],
            vec![],
        );
        let mut model = RoutingSettingsModel::seed_from_view(&original);
        model.set_route_name("original", "taken").unwrap();

        Bindings::new(latest).adopt_routing(&mut model, &[], None);

        assert!(
            model.conflicted.contains("original"),
            "the accepted destination is occupied by the reread file"
        );
    }

    #[test]
    fn a_typed_existing_route_rename_conflicts_with_a_name_added_elsewhere() {
        use crate::model::bindings::Bindings;

        let original = view(vec![], vec![route("original", vec![])], vec![]);
        let latest = view(
            vec![],
            vec![route("original", vec![]), route("taken", vec![])],
            vec![],
        );
        let mut model = RoutingSettingsModel::seed_from_view(&original);
        let mut ui = RoutingUi::default();
        ui.rename_new("original");
        ui.name_text = "taken".into();
        assert_eq!(ui.typed_rename_with_value(), Some(("original", "taken")));

        Bindings::new(latest).adopt_routing(&mut model, &[], ui.typed_rename_with_value());

        assert!(
            model.conflicted.contains("original"),
            "the destination typed in the open field is occupied by the reread file"
        );
    }

    #[test]
    fn a_typed_existing_route_name_does_not_conflict_with_an_unchanged_route() {
        use crate::model::bindings::Bindings;

        let unchanged = view(
            vec![],
            vec![route("fast", vec![]), route("slow", vec![])],
            vec![],
        );
        let mut model = RoutingSettingsModel::seed_from_view(&unchanged);
        let mut ui = RoutingUi::default();
        ui.rename_new("slow");
        ui.name_text = "fast".into();
        assert_eq!(ui.typed_rename_with_value(), Some(("slow", "fast")));

        Bindings::new(unchanged).adopt_routing(&mut model, &[], ui.typed_rename_with_value());

        assert!(
            model.conflicted.is_empty(),
            "an invalid duplicate name already present in the base is not a concurrent change"
        );
    }
}
