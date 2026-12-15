//! The category headings, empty rows, menus and name fields of the sidebar's project list, and
//! the places a drag can drop on. The sidebar's own loop draws the project rows and calls in
//! here for everything else.
use super::drag::{self, Ghost, Mark, Outcome};
use super::model::{
    CatPlace, Category, DragItem, Drop, Layout, Place, Section, category_step, project_step,
};
use super::state::{Action, LayoutState, NameEdit, NameTarget};
use crate::core_client::web_shell::dom as web_dom;
use crate::panes::category_widgets::{
    HEADER_GAP, HeaderView, UNCATEGORIZED_ZONE, category_header, empty_category_row,
};
use crate::panes::sidebar_widgets::Attention;
use crate::theme::icons;
use crate::theme::tokens::{SP_2, palette};
use crate::theme::widgets::{accessible, reason_label};
use egui::{Button, Id, Rect, Response, Role, Ui, WidgetInfo, vec2};
use std::collections::{BTreeMap, BTreeSet};
use workbench_protocol::{ids::ProjectId, views::ProjectSummary};

/// What the project list is made of, top to bottom.
pub enum Entry<'a> {
    Project {
        project: &'a ProjectSummary,
        at: Spot,
    },
    Header(HeaderEntry<'a>),
    /// The row of an open category that has no project to show.
    Empty {
        category: &'a str,
    },
    /// The name field of a category that is not made yet.
    Creating,
}

/// Where a project row is: what Move up and Move down do, and whether it ends its section.
pub struct Spot {
    pub section: Section,
    pub up: Option<Place>,
    pub down: Option<Place>,
    pub ends_section: bool,
}

pub struct HeaderEntry<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub open: bool,
    /// The projects of the category that are shown (not hidden).
    pub projects: Vec<&'a ProjectSummary>,
    /// The space above it: a gap after other rows, the place of the Uncategorized when it is
    /// first.
    pub lead: f32,
    /// The uncategorized list shows nothing and this is the first category.
    pub tops_empty_uncategorized: bool,
    pub up: Option<CatPlace>,
    pub down: Option<CatPlace>,
}

/// The rows of the project list. `hidden` projects and ids the listing does not hold are left
/// out; an open category with nothing to show gets an empty row.
pub fn entries<'a>(
    display: &'a Layout,
    summaries: &BTreeMap<&ProjectId, &'a ProjectSummary>,
    hidden: &BTreeSet<ProjectId>,
    collapsed: &BTreeSet<String>,
    creating: bool,
) -> Vec<Entry<'a>> {
    let visible = |ids: &'a [ProjectId]| -> Vec<&'a ProjectSummary> {
        ids.iter()
            .filter(|id| !hidden.contains(*id))
            .filter_map(|id| summaries.get(id).copied())
            .collect()
    };
    let mut rows = Vec::new();
    let push_projects =
        |rows: &mut Vec<Entry<'a>>, section: Section, shown: &[&'a ProjectSummary]| {
            let ids: Vec<ProjectId> = shown.iter().map(|p| p.id.clone()).collect();
            for (index, project) in shown.iter().enumerate() {
                rows.push(Entry::Project {
                    project,
                    at: Spot {
                        up: project_step(&ids, &project.id, true, &section),
                        down: project_step(&ids, &project.id, false, &section),
                        ends_section: index + 1 == shown.len(),
                        section: section.clone(),
                    },
                });
            }
        };
    let top = visible(&display.uncategorized);
    push_projects(&mut rows, Section::Uncategorized, &top);
    let ids: Vec<&str> = display.categories.iter().map(|c| c.id.as_str()).collect();
    for (index, category) in display.categories.iter().enumerate() {
        let projects = visible(&category.projects);
        let open = !collapsed.contains(&category.id);
        rows.push(Entry::Header(HeaderEntry {
            id: &category.id,
            name: &category.name,
            open,
            projects: projects.clone(),
            lead: if index > 0 || !top.is_empty() {
                HEADER_GAP
            } else {
                UNCATEGORIZED_ZONE
            },
            tops_empty_uncategorized: index == 0 && top.is_empty(),
            up: category_step(&ids, &category.id, true),
            down: category_step(&ids, &category.id, false),
        }));
        if open && projects.is_empty() {
            rows.push(Entry::Empty {
                category: &category.id,
            });
        } else if open {
            push_projects(&mut rows, Section::Category(category.id.clone()), &projects);
        }
    }
    if creating {
        rows.push(Entry::Creating);
    }
    rows
}

/// The pieces of the feature that the drawing reads and changes.
pub struct CatUi<'a> {
    pub state: &'a mut LayoutState,
    pub collapsed: &'a mut BTreeSet<String>,
    /// Whether a project has a run that works and what asks for the person.
    pub rollup: &'a dyn Fn(&ProjectId) -> (bool, Attention),
    /// A finger has no drag.
    pub touch: bool,
    /// The open category block: its id and where it begins.
    open_block: Option<(String, f32)>,
}

impl<'a> CatUi<'a> {
    pub fn new(
        state: &'a mut LayoutState,
        collapsed: &'a mut BTreeSet<String>,
        rollup: &'a dyn Fn(&ProjectId) -> (bool, Attention),
        touch: bool,
    ) -> Self {
        state.slots.clear();
        Self {
            state,
            collapsed,
            rollup,
            touch,
            open_block: None,
        }
    }

    /// Whether a drag may start now.
    pub fn can_drag(&self) -> bool {
        !self.touch && self.state.editable()
    }

    pub fn can_edit(&self) -> bool {
        self.state.editable()
    }

    fn held(&self, ui: &Ui) -> Option<DragItem> {
        drag::held(ui.ctx())
    }

    fn dim(ui: &Ui, rect: Rect) {
        ui.painter()
            .rect_filled(rect, 0.0, palette().CANVAS.gamma_multiply(0.6));
    }

    fn begin_edit(&mut self, target: NameTarget, text: String) {
        if self.can_edit() {
            self.state.name_edit = Some(NameEdit {
                target,
                text,
                focus: true,
            });
        }
    }

    /// Starts naming a new category (the toolbar's button, the menus).
    pub fn start_new(&mut self, first: Option<ProjectId>) {
        self.begin_edit(NameTarget::New(first), String::new());
    }

    pub fn collapse_all(&mut self, categories: impl IntoIterator<Item = String>) {
        self.collapsed.extend(categories);
    }

    fn edit_action(&mut self, item: DragItem, drop: Drop) {
        self.state.actions.push(Action::Drop(item, drop));
    }

    /// Called after a project row and its threads were drawn from `top`: records the places
    /// around it and fades it while it is the one held.
    pub fn project_block(&mut self, ui: &Ui, project: &ProjectId, at: &Spot, top: f32) {
        let area = ui.max_rect();
        let x = (area.left(), area.right());
        let bottom = ui.min_rect().bottom();
        let rect = Rect::from_min_max(
            egui::pos2(area.left(), top),
            egui::pos2(area.right(), bottom),
        );
        let slots = &mut self.state.slots;
        slots.project(
            top,
            Mark::Line {
                y: top,
                x,
                label: None,
            },
            Place::Before(project.clone(), at.section.clone()),
        );
        if at.ends_section {
            slots.project(
                bottom,
                Mark::Line {
                    y: bottom,
                    x,
                    label: None,
                },
                Place::End(at.section.clone()),
            );
        }
        if self.held(ui) == Some(DragItem::Project(project.clone())) {
            Self::dim(ui, rect);
        }
    }

    /// The menu and drag of a project row's title.
    pub fn project_title(
        &mut self,
        title: &Response,
        project: &ProjectSummary,
        at: &Spot,
        can_settings: bool,
    ) -> (bool, bool) {
        let item = DragItem::Project(project.id.clone());
        if self.can_drag() {
            title.dnd_set_drag_payload(item.clone());
        }
        let (mut new_thread, mut settings) = (false, false);
        let editable = self.can_edit();
        let categories = self.state.category_names();
        let current = self
            .state
            .section_of(&project.id)
            .unwrap_or(Section::Uncategorized);
        let mut actions = Vec::new();
        let mut start_new = false;
        title.context_menu(|ui| {
            ui.label(crate::theme::text::muted(&project.display_name));
            ui.add_enabled_ui(editable, |ui| {
                let move_to =
                    ui.menu_button(icons::with_icon(icons::FOLDER_SIMPLE, "Move to"), |ui| {
                        let mut choice = |ui: &mut Ui, name: &str, section: Section| {
                            let is_current = current == section;
                            let mut button = Button::selectable(is_current, name);
                            if is_current {
                                button = button.right_text(icons::CHECK);
                            }
                            let response = ui.add(button);
                            response.widget_info(|| {
                                WidgetInfo::selected(Role::Button, true, is_current, name)
                            });
                            if response.clicked() {
                                // Choosing where the project already is changes nothing.
                                if !is_current {
                                    actions.push(Place::End(section));
                                }
                                ui.close();
                            }
                        };
                        choice(ui, "Uncategorized", Section::Uncategorized);
                        for (id, name) in &categories {
                            choice(ui, name, Section::Category(id.clone()));
                        }
                        ui.separator();
                        if menu_item(ui, icons::FOLDER_PLUS, "New category…", true).clicked() {
                            start_new = true;
                            ui.close();
                        }
                    });
                accessible(&move_to.response, "Move to");
                for (label, icon, place) in [
                    ("Move up", icons::ARROW_UP, &at.up),
                    ("Move down", icons::ARROW_DOWN, &at.down),
                ] {
                    let response = menu_item(ui, icon, label, place.is_some());
                    if response.clicked()
                        && let Some(place) = place
                    {
                        actions.push(place.clone());
                        ui.close();
                    }
                }
            });
            ui.separator();
            let thread = menu_item(ui, icons::PLUS, "New thread", true);
            if thread.clicked() {
                new_thread = true;
                ui.close();
            }
            if can_settings {
                let item = menu_item(ui, icons::GEAR_SIX, "Project settings", true);
                if item.clicked() {
                    settings = true;
                    ui.close();
                }
            }
        });
        for place in actions {
            self.edit_action(item.clone(), Drop::Project(place));
        }
        if start_new {
            self.start_new(Some(project.id.clone()));
        }
        (new_thread, settings)
    }

    /// Draws an entry that is not a project row.
    pub fn entry(&mut self, ui: &mut Ui, entry: &Entry<'_>, all_categories: &[String]) {
        match entry {
            Entry::Project { .. } => {}
            Entry::Header(header) => self.header(ui, header, all_categories),
            Entry::Empty { category } => self.empty(ui, category),
            Entry::Creating => self.creating(ui),
        }
    }

    fn empty(&mut self, ui: &mut Ui, category: &str) {
        let held = matches!(self.held(ui), Some(DragItem::Project(_)));
        let rect = empty_category_row(ui, false);
        if held && self.can_edit() {
            self.state.slots.project(
                rect.center().y,
                Mark::Into(rect),
                Place::End(Section::Category(category.to_owned())),
            );
        }
    }

    fn header(&mut self, ui: &mut Ui, header: &HeaderEntry<'_>, all_categories: &[String]) {
        self.close_block(ui);
        let editing = matches!(
            &self.state.name_edit,
            Some(NameEdit { target: NameTarget::Rename(id), .. }) if id == header.id
        );
        let (running, attention) = if header.open {
            (false, Attention::default())
        } else {
            header.projects.iter().fold(
                (false, Attention::default()),
                |(running, attention), project| {
                    let (r, a) = (self.rollup)(&project.id);
                    (running || r, attention.merge(a))
                },
            )
        };
        let id = header.id.to_owned();
        let top = ui
            .push_id(("category", header.id), |ui| {
                if editing {
                    let top = ui.cursor().top();
                    ui.add_space(header.lead);
                    self.name_field(ui);
                    return top;
                }
                let shown = category_header(
                    ui,
                    HeaderView {
                        name: header.name,
                        open: header.open,
                        count: header.projects.len(),
                        running,
                        attention,
                        highlight: false,
                        lead: header.lead,
                    },
                );
                if shown.response.clicked() {
                    if header.open {
                        self.collapsed.insert(id.clone());
                    } else {
                        self.collapsed.remove(&id);
                    }
                }
                if self.can_drag() {
                    shown
                        .response
                        .dnd_set_drag_payload(DragItem::Category(id.clone()));
                }
                self.header_menu(&shown.response, header, all_categories);
                self.header_slots(ui, header, &shown);
                self.confirm_delete(ui, header, shown.bar);
                shown.top
            })
            .inner;
        self.open_block = Some((id, top));
    }

    fn header_slots(
        &mut self,
        ui: &Ui,
        header: &HeaderEntry<'_>,
        shown: &crate::panes::category_widgets::Header,
    ) {
        let area = ui.max_rect();
        let x = (area.left(), area.right());
        let bar = shown.bar;
        let edge = bar.top() - header.lead / 2.0;
        let slots = &mut self.state.slots;
        slots.category(
            bar.top(),
            Mark::Thick { y: edge, x },
            CatPlace::Before(header.id.to_owned()),
        );
        let section = Section::Category(header.id.to_owned());
        // What is dropped on the heading itself, its top edge included, goes to its category.
        let on_bar = (bar.top(), bar.bottom());
        if header.tops_empty_uncategorized {
            // The place above the first heading is kept free whether or not something is held,
            // so that no row moves when a drag starts. It ends short of the heading's top edge.
            let zone = (bar.top() - header.lead, bar.top() - 0.5);
            slots.project_in(
                zone,
                (zone.0 + zone.1) / 2.0,
                Mark::Line {
                    y: bar.top() - 2.0,
                    x,
                    label: Some("Uncategorized"),
                },
                Place::End(Section::Uncategorized),
            );
        }
        if !header.open {
            slots.project_in(on_bar, bar.center().y, Mark::Into(bar), Place::End(section));
        } else if let Some(first) = header.projects.first() {
            slots.project_in(
                on_bar,
                bar.center().y,
                Mark::Line {
                    y: bar.bottom(),
                    x,
                    label: None,
                },
                Place::Before(first.id.clone(), section),
            );
        } else {
            slots.project_in(on_bar, bar.center().y, Mark::Into(bar), Place::End(section));
        }
    }

    fn header_menu(&mut self, response: &Response, header: &HeaderEntry<'_>, all: &[String]) {
        let editable = self.can_edit();
        let id = header.id.to_owned();
        let has_projects = self
            .state
            .shown()
            .and_then(|layout| layout.category(&id))
            .is_some_and(|c| !c.projects.is_empty());
        let mut picked = None;
        response.context_menu(|ui| {
            ui.add_enabled_ui(editable, |ui| {
                if menu_item(ui, icons::PENCIL_SIMPLE, "Rename category…", true).clicked() {
                    picked = Some(Pick::Rename);
                    ui.close();
                }
                if menu_item(ui, icons::FOLDER_PLUS, "New category", true).clicked() {
                    picked = Some(Pick::New);
                    ui.close();
                }
                ui.separator();
                for (label, icon, place) in [
                    ("Move up", icons::ARROW_UP, &header.up),
                    ("Move down", icons::ARROW_DOWN, &header.down),
                ] {
                    let item = menu_item(ui, icon, label, place.is_some());
                    if item.clicked()
                        && let Some(place) = place
                    {
                        picked = Some(Pick::Move(place.clone()));
                        ui.close();
                    }
                }
            });
            let collapse_all = menu_item(
                ui,
                icons::ARROWS_IN_LINE_VERTICAL,
                "Collapse all categories",
                true,
            );
            if collapse_all.clicked() {
                picked = Some(Pick::CollapseAll);
                ui.close();
            }
            ui.add_enabled_ui(editable, |ui| {
                ui.separator();
                let delete = ui.button(
                    egui::RichText::new(icons::with_icon(icons::TRASH, "Delete category"))
                        .color(palette().ERROR_FG),
                );
                accessible(&delete, "Delete category");
                if delete.clicked() {
                    picked = Some(Pick::Delete);
                    ui.close();
                }
            });
        });
        match picked {
            Some(Pick::Rename) => {
                self.begin_edit(NameTarget::Rename(id), header.name.to_owned());
            }
            Some(Pick::New) => self.start_new(None),
            Some(Pick::Move(place)) => {
                self.edit_action(DragItem::Category(id), Drop::Category(place));
            }
            Some(Pick::CollapseAll) => self.collapse_all(all.iter().cloned()),
            Some(Pick::Delete) if has_projects => self.state.confirm_delete = Some(id),
            Some(Pick::Delete) => self.state.actions.push(Action::Delete(id)),
            None => {}
        }
    }

    fn confirm_delete(&mut self, ui: &Ui, header: &HeaderEntry<'_>, bar: Rect) {
        if self.state.confirm_delete.as_deref() != Some(header.id) {
            return;
        }
        if !ui.is_visible() {
            // The list is not shown (its tab is hidden, or the one-column screen is up): the
            // heading the question belongs to is gone, so the question is too.
            self.state.confirm_delete = None;
            return;
        }
        let count = self
            .state
            .shown()
            .and_then(|layout| layout.category(header.id))
            .map_or(0, |c| c.projects.len());
        let mut done = None;
        egui::Area::new(Id::unique(("delete-category", header.id)))
            .order(egui::Order::Foreground)
            .fixed_pos(bar.left_bottom() + vec2(SP_2, 2.0))
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_max_width((bar.width() - 2.0 * SP_2).max(160.0));
                    ui.label(egui::RichText::new(format!("Delete “{}”?", header.name)).strong());
                    let noun = if count == 1 { "project moves" } else { "projects move" };
                    ui.label(crate::theme::text::muted(format!(
                        "Its {count} {noun} to the end of Uncategorized. No project or thread is deleted."
                    )));
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            done = Some(false);
                        }
                        let delete = egui::Button::new(
                            egui::RichText::new("Delete category").color(palette().ERROR_FG),
                        );
                        if ui.add(delete).clicked() {
                            done = Some(true);
                        }
                    });
                });
            });
        if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            done = Some(false);
        }
        match done {
            Some(true) => {
                self.state.confirm_delete = None;
                self.state
                    .actions
                    .push(Action::Delete(header.id.to_owned()));
            }
            Some(false) => self.state.confirm_delete = None,
            None => {}
        }
    }

    fn creating(&mut self, ui: &mut Ui) {
        self.close_block(ui);
        ui.add_space(HEADER_GAP);
        self.name_field(ui);
        empty_category_row(ui, false);
    }

    /// What the core said about the saved order, at the top of the list, with a way to read it
    /// again when the read failed.
    pub fn notice(&mut self, ui: &mut Ui) {
        let Some(notice) = self.state.notice_text() else {
            return;
        };
        reason_label(ui, palette().ERROR_FG, notice);
        if self.state.can_retry() {
            let retry = ui.button(icons::with_icon(icons::ARROWS_CLOCKWISE, "Retry"));
            if retry.clicked() {
                self.state.actions.push(Action::Retry);
            }
        }
    }

    /// The name field of a category being made or renamed.
    fn name_field(&mut self, ui: &mut Ui) {
        let Some(edit) = self.state.name_edit.as_mut() else {
            return;
        };
        let width = ui.available_width();
        // The field is asked for the focus, and the list scrolled to it, until it shows: the
        // page's input takes the focus only once it is in view.
        let probe = Rect::from_min_size(ui.cursor().min, vec2(width, ui.spacing().interact_size.y));
        let pending = edit.focus;
        let in_view = ui.clip_rect().y_range().contains(probe.top())
            && ui.clip_rect().y_range().contains(probe.bottom());
        let focus = pending && in_view;
        if focus {
            edit.focus = false;
        } else if pending {
            ui.scroll_to_rect(probe, Some(egui::Align::Center));
            ui.ctx().request_repaint();
        }
        let (cancelled, done) = if let Some(line) = web_dom::line(
            ui,
            (
                super::super::CATEGORY_NAME_FIELD,
                "Category name",
                "New category",
            ),
            focus,
            &mut edit.text,
            width,
        ) {
            let cancelled =
                web_dom::consume_key_any(ui.ctx(), egui::Modifiers::NONE, egui::Key::Escape);
            (cancelled, line.edit.submitted || line.blurred)
        } else {
            let id = ui.scope_id().with("category-name");
            let output = egui::TextEdit::singleline(&mut edit.text)
                .id(id)
                .hint_text("New category")
                .desired_width(width)
                .show(ui);
            let field = output.response;
            if focus {
                field.request_focus();
                // What is typed next replaces the name that was there.
                let mut state = output.state;
                let end = egui::text::CCursor::new(edit.text.chars().count());
                state
                    .cursor
                    .set_char_range(Some(egui::text::CCursorRange::two(
                        egui::text::CCursor::new(0),
                        end,
                    )));
                state.store(ui.ctx(), id);
            }
            (
                ui.input(|input| input.key_pressed(egui::Key::Escape)),
                field.lost_focus(),
            )
        };
        if cancelled {
            self.state.name_edit = None;
        } else if done && let Some(edit) = self.state.name_edit.take() {
            let name = edit.text.trim().to_owned();
            match edit.target {
                NameTarget::New(first) => {
                    let name = if name.is_empty() {
                        "New category".to_owned()
                    } else {
                        name
                    };
                    self.state.actions.push(Action::NewCategory { name, first });
                }
                NameTarget::Rename(id) if !name.is_empty() => {
                    self.state.actions.push(Action::Rename { id, name });
                }
                NameTarget::Rename(_) => {}
            }
        }
    }

    /// Ends the open category's block: fades it while it is the one held and records the
    /// place after it.
    fn close_block(&mut self, ui: &Ui) {
        let Some((id, top)) = self.open_block.take() else {
            return;
        };
        if self.held(ui) == Some(DragItem::Category(id)) {
            let area = ui.max_rect();
            let bottom = ui.min_rect().bottom();
            Self::dim(
                ui,
                Rect::from_min_max(
                    egui::pos2(area.left(), top),
                    egui::pos2(area.right(), bottom),
                ),
            );
        }
    }

    /// Everything after the rows: the place after the last category, the notice, the menu of
    /// the empty space, and the drop.
    pub fn finish(
        &mut self,
        ui: &mut Ui,
        layout_has_categories: bool,
        names: &BTreeMap<String, String>,
    ) {
        let bottom = ui.min_rect().bottom();
        self.close_block(ui);
        if layout_has_categories {
            let area = ui.max_rect();
            self.state.slots.category(
                bottom,
                Mark::Thick {
                    y: bottom,
                    x: (area.left(), area.right()),
                },
                CatPlace::End,
            );
        }
        self.margin_menu(ui);
        let viewport = ui.clip_rect();
        let outcome = drag::drive(
            ui,
            &self.state.slots,
            self.state.base.as_ref().map(|b| &b.layout),
            viewport,
            |item| match item {
                DragItem::Project(id) => Ghost {
                    name: names
                        .get(id.as_str())
                        .cloned()
                        .unwrap_or_else(|| id.as_str().to_owned()),
                    note: None,
                },
                DragItem::Category(id) => {
                    let count = self
                        .state
                        .shown()
                        .and_then(|l| l.category(id))
                        .map_or(0, |c| c.projects.len());
                    Ghost {
                        name: self
                            .state
                            .shown()
                            .and_then(|l| l.category(id))
                            .map(|c| c.name.clone())
                            .unwrap_or_default(),
                        note: (count > 0).then(|| {
                            format!(
                                "{count} project{} move with it",
                                if count == 1 { "" } else { "s" }
                            )
                        }),
                    }
                }
            },
        );
        if let Outcome::Dropped(item, drop) = outcome {
            self.edit_action(item, drop);
        }
    }

    fn margin_menu(&mut self, ui: &mut Ui) {
        let height = ui.available_height().max(SP_2 * 3.0);
        let (_, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), height), egui::Sense::click());
        let editable = self.can_edit();
        let all: Vec<String> = self
            .state
            .shown()
            .map(|l| l.categories.iter().map(|c| c.id.clone()).collect())
            .unwrap_or_default();
        let (mut new, mut collapse) = (false, false);
        response.context_menu(|ui| {
            if menu_item(ui, icons::FOLDER_PLUS, "New category", editable).clicked() {
                new = true;
                ui.close();
            }
            let collapse_all = menu_item(
                ui,
                icons::ARROWS_IN_LINE_VERTICAL,
                "Collapse all categories",
                true,
            );
            if collapse_all.clicked() {
                collapse = true;
                ui.close();
            }
        });
        if new {
            self.start_new(None);
        }
        if collapse {
            self.collapse_all(all);
        }
    }
}

/// A menu line: `icon` and `label`, named by the label alone.
fn menu_item(ui: &mut Ui, icon: &str, label: &str, enabled: bool) -> Response {
    let response = ui.add_enabled(enabled, Button::new(icons::with_icon(icon, label)));
    accessible(&response, label);
    response
}

enum Pick {
    Rename,
    New,
    Move(CatPlace),
    CollapseAll,
    Delete,
}

/// The names of the categories of `layout`, by id.
pub fn category_ids(layout: &Layout) -> Vec<String> {
    layout
        .categories
        .iter()
        .map(|c: &Category| c.id.clone())
        .collect()
}
