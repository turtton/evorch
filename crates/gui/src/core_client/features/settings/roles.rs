//! The Agent Roles section of Model Settings: every role in one table, grouped as Core
//! agents, Specialists and System, with its chain, what the chain resolves to and its
//! warnings, and the role picked in the table edited in the pane beside it. Save and Discard
//! are for that one role.

use super::reorder::{Reorder, move_entry};
use super::rows::{
    block_title, chip, click_row, error_chip, muted_chip, named_combo, named_row, route_chip,
    warning_chip,
};
use crate::model::role_settings::{
    Binding as CategoryBindingConfig, Binding as RoleBindingConfig, ChainEntry as ChainEntryConfig,
    ChainPurpose, ChainRoutes, ImageInputNotes, ROLES, RoleGroup, RoleInfo, RoleSettingsModel,
    parts, parts_mut, review_route_overlap,
};
use crate::panes::role_settings::{
    CHAT_ROUTES, IMAGE_GENERATION_DISABLED, IMAGE_ROUTES, effort_picker, generation, optional_text,
};
use crate::theme::{
    icons,
    text::{h3, medium, muted},
    tokens::*,
    widgets::{accessible, ghost, icon_button, radio, radio_value, reason_label},
};
use egui::{Rect, Sense, UiBuilder, vec2};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use workbench_protocol::namespaces::settings::ChainWhenUnavailable;

/// What the pane asks of Model Settings beyond editing the draft.
pub(super) enum RolesAction {
    /// Open Routing on a new route of this name, and come back once it is saved.
    CreateRoute(String),
}

#[derive(Default)]
pub(super) struct RolesUi {
    /// The category whose override is open for editing in the pane.
    editing: Option<String>,
    /// The chain's first route takes the keyboard on the next frame ("Choose an existing route").
    focus_head: bool,
}

impl RolesUi {
    pub(super) fn stop_editing(&mut self) {
        self.editing = None;
    }
}

/// What the table and the pane read of the model while the draft is being edited.
struct Context {
    conversation: ChainRoutes,
    image: ChainRoutes,
    efforts: BTreeMap<String, Vec<String>>,
    route_names: BTreeSet<String>,
    /// The categories the core offers for each role (by address).
    category_ids: BTreeMap<String, Vec<String>>,
    /// What each route resolves to now: its first candidate, `profile · model`.
    targets: BTreeMap<String, String>,
    image_input: Option<Arc<ImageInputNotes>>,
}

impl Context {
    fn of(model: &RoleSettingsModel) -> Self {
        Self {
            conversation: model.chain_routes(ChainPurpose::Conversation),
            image: model.chain_routes(ChainPurpose::ImageGeneration),
            efforts: model.route_efforts.clone(),
            route_names: model.route_names.clone(),
            category_ids: model.category_ids.clone(),
            targets: model
                .routes
                .keys()
                .filter_map(|route| Some((route.clone(), model.resolved_target(route)?)))
                .collect(),
            image_input: model.image_input.clone(),
        }
    }

    fn routes_for(&self, role: &RoleInfo) -> &ChainRoutes {
        if role.is_image_generator() {
            &self.image
        } else {
            &self.conversation
        }
    }
}

/// Draws the section into the body of the modal, which is `height` tall: the table on the left
/// and the selected role on the right, each scrolling on its own.
pub(super) fn roles_body(
    ui: &mut egui::Ui,
    model: &mut RoleSettingsModel,
    state: &mut RolesUi,
    stale: Option<&str>,
    height: f32,
    editable: bool,
) -> Option<RolesAction> {
    let mut action = None;
    ui.spacing_mut().item_spacing = vec2(SP_2, SP_2);
    for message in [stale, model.error.as_deref()].into_iter().flatten() {
        reason_label(ui, palette().ERROR_FG, message);
    }
    if model.routes_empty {
        ui.colored_label(
            palette().WARNING_FG,
            "No routes configured. Roles without a matching route fail when used. Create the routes in Routing.",
        );
    }
    let remaining = (height - ui.min_rect().height() - SP_2).max(ROW_DENSE * 6.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), remaining), Sense::hover());
    let list_width = (rect.width() * 0.56).clamp(260.0, (rect.width() - 280.0).max(260.0));
    let list = Rect::from_min_size(rect.min, vec2(list_width, rect.height()));
    let detail_rect = Rect::from_min_max(egui::pos2(list.max.x + SP_3, rect.min.y), rect.max);
    ui.painter().vline(
        list.max.x + SP_3 / 2.0,
        rect.y_range(),
        egui::Stroke::new(1.0, palette().BORDER),
    );
    let context = Context::of(model);
    let mut list_ui = ui.new_child(UiBuilder::new().max_rect(list));
    list_ui.set_clip_rect(list.intersect(ui.clip_rect()));
    egui::ScrollArea::vertical()
        .id_salt("roles-list")
        .auto_shrink([false, false])
        .show(&mut list_ui, |ui| {
            role_table(ui, model, &context);
            ui.add_enabled_ui(editable, |ui| self_improvement(ui, model, &context));
        });
    let mut detail_ui = ui.new_child(UiBuilder::new().max_rect(detail_rect));
    detail_ui.set_clip_rect(detail_rect.intersect(ui.clip_rect()));
    egui::ScrollArea::vertical()
        .id_salt(("roles-detail", model.selected))
        .auto_shrink([false, false])
        .show(&mut detail_ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(SP_2, SP_2);
            action = ui
                .add_enabled_ui(editable, |ui| detail(ui, model, state, &context))
                .inner;
        });
    action
}

fn role_table(ui: &mut egui::Ui, model: &mut RoleSettingsModel, context: &Context) {
    ui.spacing_mut().item_spacing = vec2(SP_2, SP_1);
    ui.horizontal(|ui| {
        ui.add_space(SP_2);
        role_column(ui, ROW_DENSE - SP_2, muted("Role"));
        ui.label(muted("Model chain"));
    });
    for group in RoleGroup::ALL {
        ui.add_space(SP_2);
        let count = ROLES.iter().filter(|role| role.group == group).count();
        block_title(ui, &format!("{} · {count}", group.title()));
        for role in ROLES.iter().filter(|role| role.group == group) {
            let selected = model.selected == Some(role.address);
            let response = click_row(
                ui,
                ROW_DENSE + SP_2,
                selected,
                |ui| {
                    role_column(ui, ROW_DENSE, medium(role.label).color(palette().TEXT));
                    chain_summary(ui, model, context, role);
                },
                |ui| {
                    ui.label(egui::RichText::new(icons::CARET_RIGHT).color(palette().TEXT_MUTED));
                    if let (_, Some(categories)) = parts(&model.agents, role.address) {
                        let ids: Vec<&String> = model
                            .categories_of(role.address)
                            .iter()
                            .filter(|id| !is_learning_category(id))
                            .collect();
                        let total = ids.len();
                        let set = ids
                            .iter()
                            .filter(|id| {
                                categories.get(id.as_str()).is_some_and(|binding| {
                                    *binding != CategoryBindingConfig::default()
                                })
                            })
                            .count();
                        if set > 0 {
                            chip(
                                ui,
                                format!("{set} / {total} set"),
                                palette().INFO,
                                palette().UNREAD_SURFACE,
                            );
                        } else {
                            muted_chip(ui, format!("0 / {total}"));
                        }
                    }
                    if model.conflicted.contains(role.address) {
                        error_chip(ui, "Changed elsewhere");
                    } else if model.role_is_dirty(role) {
                        warning_chip(ui, "Unsaved");
                    }
                },
            );
            named_row(&response, role.label);
            if response.clicked() {
                model.selected = Some(role.address);
            }
            if role.key == "multimodal_looker"
                && let Some(notes) = &context.image_input
            {
                image_input_warnings(ui, &notes.multimodal_looker, &notes.source);
            }
        }
    }
    ui.add_space(SP_2);
    ui.label(muted(
        "Boxes are route names; the grey text is what they resolve to (provider · model · effort). \"Inherits\" means the role uses the route named after it.",
    ));
}

/// A model of automatic learning: the category that holds it, set in the self-improvement
/// section instead of among its role's category overrides.
struct LearningModel {
    role: &'static str,
    category: &'static str,
    name: &'static str,
    inherit_label: &'static str,
    /// Extraction uses only the head of its chain.
    fallbacks: bool,
}

const LEARNING_MODELS: [LearningModel; 2] = [
    LearningModel {
        role: "worker",
        category: "lesson",
        name: "Lesson extraction",
        inherit_label: "Default (Worker quick)",
        fallbacks: false,
    },
    LearningModel {
        role: "reviewer",
        category: "lesson_review",
        name: "Lesson review",
        inherit_label: "Default (Reviewer)",
        fallbacks: true,
    },
];

fn is_learning_category(id: &str) -> bool {
    LEARNING_MODELS.iter().any(|model| model.category == id)
}

/// The models of automatic learning. A core that does not offer the categories shows none.
fn self_improvement(ui: &mut egui::Ui, model: &mut RoleSettingsModel, context: &Context) {
    let offered: Vec<&LearningModel> = LEARNING_MODELS
        .iter()
        .filter(|learning| {
            model
                .categories_of(learning.role)
                .iter()
                .any(|id| id == learning.category)
        })
        .collect();
    if offered.is_empty() {
        return;
    }
    ui.add_space(SP_2);
    block_title(ui, "Self-improvement");
    for learning in offered {
        let (_, Some(categories)) = parts_mut(&mut model.agents, learning.role) else {
            continue;
        };
        let mut draft = categories
            .get(learning.category)
            .cloned()
            .unwrap_or_default();
        let before = draft.clone();
        ui.label(medium(learning.name).color(palette().TEXT));
        chain_editor(
            ui,
            &mut draft.models,
            &Chain {
                name: &format!("{} route", learning.name),
                routes: &context.conversation,
                requirement: CHAT_ROUTES,
                inherit_label: learning.inherit_label,
                focus_head: false,
                stages: learning.fallbacks,
                fallbacks: learning.fallbacks,
            },
            context,
        );
        let changed = draft != before;
        if draft == CategoryBindingConfig::default() {
            categories.remove(learning.category);
        } else {
            categories.insert(learning.category.to_owned(), draft);
        }
        // "Save role" saves the selected role only, so the edited one is selected.
        if changed {
            model.selected = Some(learning.role);
        }
    }
    ui.label(muted(
        "Models for extracting and reviewing lessons, saved with their role. Restart the core after changing the extraction model.",
    ));
}

const ROLE_COLUMN: f32 = 132.0;

/// The first column of a row: a name, left aligned in a fixed width.
fn role_column(ui: &mut egui::Ui, height: f32, text: egui::RichText) {
    ui.allocate_ui_with_layout(
        vec2(ROLE_COLUMN, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| ui.add(egui::Label::new(text).truncate()),
    );
}

/// The chain of a role on one line: its routes and what the first resolves to, or why it has
/// none. A compactor that inherits is not a problem; an image generator without a chain is off.
fn chain_summary(ui: &mut egui::Ui, model: &RoleSettingsModel, context: &Context, role: &RoleInfo) {
    let (binding, _) = parts(&model.agents, role.address);
    let explicit = !binding.models.is_empty();
    if !explicit && role.is_compactor() {
        ui.label(muted("Not set (running role's chain)"));
        return;
    }
    if !explicit && role.is_image_generator() {
        ui.label(muted(IMAGE_GENERATION_DISABLED));
        return;
    }
    if !explicit {
        ui.label(muted("Inherits"));
    }
    let routes: Vec<&str> = if explicit {
        binding
            .models
            .iter()
            .map(|entry| entry.route.as_str())
            .collect()
    } else {
        vec![role.key]
    };
    for (index, route) in routes.iter().take(2).enumerate() {
        if index > 0 {
            ui.label(egui::RichText::new(icons::ARROW_RIGHT).color(palette().TEXT_MUTED));
        }
        route_chip(ui, *route);
    }
    if routes.len() > 2 {
        muted_chip(ui, format!("+{}", routes.len() - 2));
    }
    let head = routes[0];
    if routes
        .iter()
        .any(|route| !context.route_names.contains(*route))
    {
        warning_chip(ui, format!("{} No route", icons::WARNING));
        return;
    }
    if let Some(target) = context.targets.get(head) {
        let effort = binding
            .models
            .first()
            .and_then(|entry| entry.reasoning_effort.as_deref());
        ui.add(
            egui::Label::new(muted(match effort {
                Some(effort) => format!("{target} · {effort}"),
                None => target.clone(),
            }))
            .truncate(),
        );
    }
}

fn detail(
    ui: &mut egui::Ui,
    model: &mut RoleSettingsModel,
    state: &mut RolesUi,
    context: &Context,
) -> Option<RolesAction> {
    let Some(role) = ROLES
        .iter()
        .find(|role| Some(role.address) == model.selected)
    else {
        ui.label(muted("Select a role to edit it."));
        return None;
    };
    let mut action = None;
    let dirty = model.role_is_dirty(role);
    let effective = model.effective_route(role).to_owned();
    let explicit = parts(&model.agents, role.address).0.head_route().is_some();
    let missing = !context.route_names.contains(&effective)
        && (explicit || !(role.is_compactor() || role.is_image_generator()));
    let conflicted = model.conflicted.contains(role.address);
    let mut discard = false;
    ui.horizontal(|ui| {
        ui.label(h3(role.label));
        muted_chip(ui, role.group.singular());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if dirty {
                discard = icon_button(
                    ui,
                    icons::ARROW_COUNTER_CLOCKWISE,
                    "Discard changes to this role",
                )
                .clicked();
            }
        });
    });
    ui.label(muted(role.blurb));
    if conflicted {
        reason_label(
            ui,
            palette().ERROR_FG,
            "This role was changed elsewhere while it had unsaved edits, so it is not saved over the newer one. Discard these edits to use the saved role.",
        );
    }
    if missing {
        no_route(ui, role, &effective, state, &mut action);
    }
    block_title(ui, "Model chain");
    let routes = context.routes_for(role);
    let (requirement, inherit_label, chain_name) = if role.is_image_generator() {
        (
            IMAGE_ROUTES,
            IMAGE_GENERATION_DISABLED,
            "Image generator route",
        )
    } else if role.is_compactor() {
        (CHAT_ROUTES, "Not set", "Compactor route")
    } else {
        (CHAT_ROUTES, "Inherit default", "Role route")
    };
    let focus_head = std::mem::take(&mut state.focus_head);
    {
        let (binding, categories) = parts_mut(&mut model.agents, role.address);
        chain_editor(
            ui,
            &mut binding.models,
            &Chain {
                name: chain_name,
                routes,
                requirement,
                inherit_label,
                focus_head,
                stages: !role.is_compactor() && !role.is_image_generator(),
                fallbacks: true,
            },
            context,
        );
        if role.key == "worker" {
            block_title(ui, "Final-review model chain");
            review_chain_editor(ui, &mut binding.review_models, false, context);
            overlap_notice(ui, review_route_overlap(binding, None));
        }
        if let Some(categories) = categories {
            category_overrides(ui, role, binding, categories, state, context, &mut action);
        }
        if !role.is_image_generator() {
            advanced(ui, role, binding);
        }
    }
    if discard {
        model.discard_role(role);
        state.stop_editing();
    }
    action
}

/// The role's route does not exist: say what happens, and offer to create it or pick another.
fn no_route(
    ui: &mut egui::Ui,
    role: &RoleInfo,
    route: &str,
    state: &mut RolesUi,
    action: &mut Option<RolesAction>,
) {
    egui::Frame::new()
        .fill(palette().WARNING_SURFACE)
        .corner_radius(egui::CornerRadius::same(R_MD))
        .inner_margin(egui::Margin::same(SP_2 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.colored_label(
                palette().WARNING_FG,
                format!(
                    "{} Undefined (no route): route {route} does not exist, so {} fails when it runs.",
                    icons::WARNING,
                    role.label
                ),
            );
            ui.horizontal_wrapped(|ui| {
                let create = ui.add_enabled(
                    !route.trim().is_empty(),
                    egui::Button::new(icons::with_icon(icons::PLUS, format!("Create route \"{route}\""))),
                );
                accessible(&create, "Create route");
                if create.clicked() {
                    *action = Some(RolesAction::CreateRoute(route.to_owned()));
                }
                let choose = ui.add(egui::Button::new(icons::with_icon(
                    icons::PATH,
                    "Choose an existing route",
                )));
                accessible(&choose, "Choose an existing route");
                if choose.clicked() {
                    state.focus_head = true;
                }
            });
            ui.label(muted(
                "Create route opens Routing in this window with the route filled in; saving it brings you back here.",
            ));
        });
}

/// The routes and wording one chain editor offers.
#[derive(Clone, Copy)]
struct Chain<'a> {
    name: &'a str,
    routes: &'a ChainRoutes,
    requirement: &'a str,
    inherit_label: &'a str,
    focus_head: bool,
    /// Whether each stage says what it does when none of its candidates can take a new run.
    /// The compactor and image generator chains have no such choice.
    stages: bool,
    /// Whether a fallback entry can be added.
    fallbacks: bool,
}

/// One chain: each entry on a row with the handle that reorders it, its route and its effort,
/// under it what it resolves to, and the trash that removes it. The head may name a route that
/// does not exist yet; the fallbacks pick from the ones that do. With two or more entries
/// the chain cannot be emptied (inherited), so it is not deleted by accident.
fn chain_editor(
    ui: &mut egui::Ui,
    models: &mut Vec<ChainEntryConfig>,
    chain: &Chain<'_>,
    context: &Context,
) {
    let Chain {
        name,
        routes,
        requirement,
        inherit_label,
        focus_head,
        stages,
        fallbacks,
    } = *chain;
    let count = models.len();
    let mut head = models.first().map(|entry| entry.route.clone());
    let can_inherit = count <= 1;
    let mut reorder = Reorder::new(ui.scope_id().with(("chain", name)), count);
    let top = ui.cursor().top();
    ui.horizontal(|ui| {
        reorder.handle(ui, name);
        ui.label(muted("1"));
        let combo = egui::ComboBox::from_id_salt((name, "head"))
            .width(190.0)
            .selected_text(head.as_deref().unwrap_or(inherit_label))
            .show_ui(ui, |ui| {
                if can_inherit {
                    ui.selectable_value(&mut head, None, inherit_label);
                }
                for route in &routes.heads {
                    ui.selectable_value(&mut head, Some(route.clone()), route);
                }
            });
        named_combo(&combo.response, name);
        if focus_head {
            combo.response.request_focus();
        }
        if let Some(entry) = models.first_mut()
            && let Some(route) = &head
        {
            entry.route.clone_from(route);
        }
        if let Some(entry) = models.first_mut() {
            entry_effort(ui, entry, context, name);
        }
    });
    match (head, models.first()) {
        (None, _) => models.clear(),
        (Some(route), None) => models.push(ChainEntryConfig::route(route)),
        (Some(_), Some(_)) => {}
    }
    resolved_line(ui, models.first(), context);
    let mut removal = None;
    let count = models.len();
    if stages && let Some(entry) = models.first_mut() {
        stage_choice(ui, name, entry, count == 1);
    }
    if count > 0 {
        trash(ui, name, 0, count, &mut removal);
    }
    for (index, entry) in models.iter_mut().enumerate().skip(1) {
        let entry_name = format!("{name} fallback {index}");
        ui.push_id(&entry_name, |ui| {
            ui.horizontal(|ui| {
                reorder.handle(ui, &entry_name);
                ui.label(muted((index + 1).to_string()));
                let combo = egui::ComboBox::from_id_salt(&entry_name)
                    .width(190.0)
                    .selected_text(entry.route.as_str())
                    .show_ui(ui, |ui| {
                        for route in &routes.existing {
                            ui.selectable_value(&mut entry.route, route.clone(), route);
                        }
                    });
                named_combo(&combo.response, &entry_name);
                entry_effort(ui, entry, context, &entry_name);
            });
            resolved_line(ui, Some(entry), context);
            if stages {
                stage_choice(ui, &entry_name, entry, index + 1 == count);
            }
        });
        trash(ui, &entry_name, index, count, &mut removal);
    }
    let area = Rect::from_x_y_ranges(ui.max_rect().x_range(), top..=ui.min_rect().bottom());
    if let Some((from, to)) = reorder.finish(ui, area) {
        move_entry(models, from, to);
    } else if let Some(index) = removal {
        models.remove(index);
    }
    // The last stage always waits, so a stage that becomes last by a move or a removal does not
    // keep a choice it can no longer make.
    if let Some(last) = models.last_mut() {
        last.when_unavailable = ChainWhenUnavailable::Wait;
    }
    for entry in models
        .iter()
        .filter(|entry| routes.misfits.contains(&entry.route))
    {
        ui.colored_label(
            palette().ERROR_FG,
            format!(
                "Route `{}` has models of another kind. {requirement}",
                entry.route
            ),
        );
    }
    if !fallbacks {
        return;
    }
    let next = routes
        .existing
        .iter()
        .find(|route| !models.iter().any(|entry| &entry.route == *route));
    let add = ui.add_enabled(
        !models.is_empty() && next.is_some(),
        ghost(icons::with_icon(icons::PLUS, "Add fallback")),
    );
    accessible(&add, &format!("Add {name} fallback"));
    if add
        .on_disabled_hover_text("Choose the first route, and define another route to fall back to")
        .clicked()
        && let Some(route) = next
    {
        models.push(ChainEntryConfig::route(route.clone()));
    }
}

/// What a stage does when none of its candidates can take a new run: wait for one, or move on
/// to the next stage. The last stage can only wait.
fn stage_choice(ui: &mut egui::Ui, name: &str, entry: &mut ChainEntryConfig, last: bool) {
    ui.horizontal_wrapped(|ui| {
        ui.add_space(SP_4);
        let wait = radio_value(
            ui,
            &mut entry.when_unavailable,
            ChainWhenUnavailable::Wait,
            "Wait until a candidate is available",
        );
        accessible(
            &wait,
            &format!("{name}: wait until a candidate is available"),
        );
        let moves = ui
            .add_enabled(
                !last,
                radio(
                    entry.when_unavailable == ChainWhenUnavailable::NextPool,
                    "Move to next pool",
                ),
            )
            .on_disabled_hover_text("The last route has no next pool: runs wait here.");
        accessible(&moves, &format!("{name}: move to next pool"));
        if moves.clicked() {
            entry.when_unavailable = ChainWhenUnavailable::NextPool;
        }
        if last {
            ui.label(muted("Last route: runs wait here."));
        }
    });
}

/// The trash of one entry, on a line of its own under its resolved target so the row itself
/// stays short.
fn trash(ui: &mut egui::Ui, name: &str, index: usize, count: usize, removal: &mut Option<usize>) {
    // The only entry is removed by choosing to inherit, not here.
    if index == 0 && count == 1 {
        return;
    }
    ui.horizontal(|ui| {
        ui.add_space(SP_4);
        if icon_button(ui, icons::TRASH, &format!("Remove {name}")).clicked() {
            *removal = Some(index);
        }
    });
}

fn resolved_line(ui: &mut egui::Ui, entry: Option<&ChainEntryConfig>, context: &Context) {
    let Some(entry) = entry else {
        return;
    };
    ui.horizontal(|ui| {
        ui.add_space(SP_4);
        match context.targets.get(&entry.route) {
            Some(target) => {
                ui.label(muted(format!("→ {target}")));
            }
            None if context.route_names.contains(&entry.route) => {
                ui.label(muted("→ the route has no candidates"));
            }
            None => {
                ui.colored_label(palette().WARNING_FG, "→ no route");
            }
        }
    });
}

fn entry_effort(ui: &mut egui::Ui, entry: &mut ChainEntryConfig, context: &Context, name: &str) {
    let choices = context
        .efforts
        .get(&entry.route)
        .map_or(&[][..], Vec::as_slice);
    if !choices.is_empty() || entry.reasoning_effort.is_some() {
        let response = effort_picker(
            ui,
            (name, "reasoning-effort"),
            "(provider default)",
            &mut entry.reasoning_effort,
            choices,
        );
        named_combo(&response, &format!("{name} reasoning effort"));
    }
}

/// The category overrides of the Worker or Reviewer: a row each, saying what it overrides or
/// that it inherits, and the one being edited open under its row.
fn category_overrides(
    ui: &mut egui::Ui,
    role: &RoleInfo,
    base: &RoleBindingConfig,
    categories: &mut BTreeMap<String, CategoryBindingConfig>,
    state: &mut RolesUi,
    context: &Context,
    action: &mut Option<RolesAction>,
) {
    let ids: Vec<String> = context
        .category_ids
        .get(role.address)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|id| !is_learning_category(id))
        .collect();
    let set = ids
        .iter()
        .filter(|id| {
            categories
                .get(id.as_str())
                .is_some_and(|binding| *binding != Default::default())
        })
        .count();
    ui.add_space(SP_2);
    ui.horizontal(|ui| {
        block_title(ui, "Category overrides");
        ui.label(muted(format!("{set} of {} set", ids.len())));
    });
    for id in ids.iter().map(String::as_str) {
        let binding = categories.get(id).cloned().unwrap_or_default();
        let overridden = binding != CategoryBindingConfig::default();
        let editing = state.editing.as_deref() == Some(id);
        let mut reset = false;
        let mut edit = false;
        let response = click_row(
            ui,
            ROW_DENSE,
            editing,
            |ui| {
                role_column(ui, ROW_DENSE, medium(id).color(palette().TEXT));
                if overridden {
                    let overlap = (role.key == "worker")
                        .then(|| review_route_overlap(base, Some(&binding)))
                        .flatten();
                    override_summary(ui, &binding, overlap.is_some(), context);
                } else {
                    ui.label(muted(format!("Inherits {}", role.label)));
                }
            },
            |ui| {
                edit =
                    icon_button(ui, icons::PENCIL_SIMPLE, &format!("Edit category {id}")).clicked();
                if overridden {
                    reset = icon_button(
                        ui,
                        icons::ARROW_COUNTER_CLOCKWISE,
                        &format!("Reset category {id}"),
                    )
                    .clicked();
                }
            },
        );
        named_row(&response, &format!("Category {id}"));
        if edit || response.clicked() {
            state.editing = if editing { None } else { Some(id.to_owned()) };
        }
        if role.key == "worker"
            && id == "visual"
            && let Some(notes) = &context.image_input
        {
            image_input_warnings(ui, &notes.visual, &notes.source);
        }
        if reset {
            categories.remove(id);
        }
        if state.editing.as_deref() == Some(id) && !reset {
            category_editor(ui, role, base, categories, id, context, action);
        }
    }
}

/// The image input warnings of the saved bindings under the row they belong to, followed by
/// what was read to make them.
fn image_input_warnings(ui: &mut egui::Ui, warnings: &[String], source: &str) {
    if warnings.is_empty() {
        return;
    }
    for warning in warnings {
        ui.colored_label(palette().WARNING_FG, warning);
    }
    ui.label(muted(source));
}

fn override_summary(
    ui: &mut egui::Ui,
    binding: &CategoryBindingConfig,
    shared_review_route: bool,
    context: &Context,
) {
    if let Some(entry) = binding.models.first() {
        route_chip(ui, &entry.route);
        let missing = !context.route_names.contains(&entry.route);
        if missing {
            warning_chip(ui, format!("{} No route", icons::WARNING));
        } else if let Some(effort) = &entry.reasoning_effort {
            ui.label(muted(effort));
        }
    }
    if let Some(entry) = binding.review_models.first() {
        ui.label(muted(format!("final review: {}", entry.route)));
    }
    if shared_review_route {
        warning_chip(ui, format!("{} Review route shared", icons::WARNING));
    }
    if let Some(preset) = &binding.preset {
        ui.label(muted(format!("preset {preset}")));
    }
    let mut tuning = Vec::new();
    if let Some(temperature) = binding.generation.temperature {
        tuning.push(format!("temp {temperature}"));
    }
    if let Some(tokens) = binding.generation.max_tokens {
        tuning.push(format!("max {tokens}"));
    }
    if !tuning.is_empty() {
        ui.label(muted(tuning.join(" · ")));
    }
}

fn review_chain_editor(
    ui: &mut egui::Ui,
    models: &mut Vec<ChainEntryConfig>,
    inherit: bool,
    context: &Context,
) {
    chain_editor(
        ui,
        models,
        &Chain {
            name: "Final-review route",
            routes: &context.conversation,
            requirement: CHAT_ROUTES,
            inherit_label: if inherit {
                "Inherit Worker final-review chain"
            } else {
                "Not configured"
            },
            focus_head: false,
            stages: true,
            fallbacks: true,
        },
        context,
    );
}

/// Says, without blocking anything, that a final-review route is also in the Worker's
/// model chain: the pair is saved and used as written, the review just may not be independent.
fn overlap_notice(ui: &mut egui::Ui, route: Option<String>) {
    let Some(route) = route else {
        return;
    };
    ui.horizontal_wrapped(|ui| {
        warning_chip(ui, format!("{} Review route shared", icons::WARNING));
        ui.label(muted(format!(
            "Route \u{201c}{route}\u{201d} is also in this Worker's model chain, so the review \
             may not be independent. You can still save and use this configuration."
        )));
    });
}

/// Edits one category override in place, under its row, where it stays beside the role it
/// overrides. An override that has been emptied is removed again.
fn category_editor(
    ui: &mut egui::Ui,
    role: &RoleInfo,
    base: &RoleBindingConfig,
    categories: &mut BTreeMap<String, CategoryBindingConfig>,
    id: &str,
    context: &Context,
    action: &mut Option<RolesAction>,
) {
    let mut draft = categories.get(id).cloned().unwrap_or_default();
    egui::Frame::new()
        .fill(palette().SURFACE)
        .stroke(egui::Stroke::new(1.0, palette().BORDER))
        .corner_radius(egui::CornerRadius::same(R_MD))
        .inner_margin(egui::Margin::same(SP_2 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.push_id(("category", id), |ui| {
                let name = format!("{id} route");
                chain_editor(
                    ui,
                    &mut draft.models,
                    &Chain {
                        name: &name,
                        routes: &context.conversation,
                        requirement: CHAT_ROUTES,
                        inherit_label: &format!("Inherit {}", role.label),
                        focus_head: false,
                        stages: true,
                        fallbacks: true,
                    },
                    context,
                );
                let effective = draft
                    .head_route()
                    .or_else(|| base.head_route())
                    .unwrap_or(role.key);
                if !context.route_names.contains(effective) {
                    ui.horizontal_wrapped(|ui| {
                        warning_chip(ui, "Undefined (no route)");
                        if ui.button("Create route").clicked() {
                            *action = Some(RolesAction::CreateRoute(effective.to_owned()));
                        }
                    });
                }
                if role.key == "worker" {
                    ui.label(medium("Final-review model chain"));
                    review_chain_editor(ui, &mut draft.review_models, true, context);
                    overlap_notice(ui, review_route_overlap(base, Some(&draft)));
                }
                optional_text(ui, "Category preset reference", &mut draft.preset);
                generation(ui, &mut draft.generation);
            });
        });
    if draft == CategoryBindingConfig::default() {
        categories.remove(id);
    } else {
        categories.insert(id.to_owned(), draft);
    }
}

/// The preset reference and the generation overrides of a role, folded away because most
/// roles use neither; the closed header says what is set.
fn advanced(ui: &mut egui::Ui, role: &RoleInfo, binding: &mut RoleBindingConfig) {
    let mut set = Vec::new();
    if let Some(preset) = &binding.preset {
        set.push(format!("preset {preset}"));
    }
    if let Some(temperature) = binding.generation.temperature {
        set.push(format!("temp {temperature}"));
    }
    if let Some(tokens) = binding.generation.max_tokens {
        set.push(format!("max {tokens}"));
    }
    let summary = if set.is_empty() {
        "Preset · Temperature · Max tokens".to_owned()
    } else {
        set.join(" · ")
    };
    ui.add_space(SP_2);
    // A compactor without a chain follows the running role, so it has nothing to tune.
    let editable = !(role.is_compactor() && binding.models.is_empty());
    ui.add_enabled_ui(editable, |ui| {
        egui::CollapsingHeader::new(crate::theme::text::section(format!("ADVANCED  {summary}")))
            .id_salt(("advanced", role.address))
            .default_open(false)
            .show(ui, |ui| {
                if !role.is_compactor() {
                    optional_text(ui, "Preset reference", &mut binding.preset);
                }
                generation(ui, &mut binding.generation);
            });
    });
}
