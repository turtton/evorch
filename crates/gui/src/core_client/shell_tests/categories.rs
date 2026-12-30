//! The project categories of the Projects tab: the headings, the menus and dragging a project or
//! a category, as the person does them, and what is sent for each.
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::{
    commands::Command,
    events::UiEvent,
    namespaces::{
        WorkspaceEvent, WorkspaceQuery, WorkspaceReply,
        workspace::{ProjectCategoryView, ProjectLayoutView, WorkspaceCommand},
    },
};

use super::*;

fn layout_view(uncategorized: &[&str], categories: &[(&str, &str, &[&str])]) -> ProjectLayoutView {
    ProjectLayoutView {
        uncategorized: uncategorized
            .iter()
            .map(|p| ProjectId::new(*p).unwrap())
            .collect(),
        categories: categories
            .iter()
            .map(|(id, name, projects)| ProjectCategoryView {
                id: (*id).into(),
                name: (*name).into(),
                projects: projects
                    .iter()
                    .map(|p| ProjectId::new(*p).unwrap())
                    .collect(),
            })
            .collect(),
        revision: Revision(4),
        unreadable: None,
    }
}

/// The fixture's layout: `website` apart, `evorch` in Work, and an empty Archive.
fn two_categories() -> ProjectLayoutView {
    layout_view(
        &["proj-2"],
        &[
            ("cat-work", "Work", &["proj-1"]),
            ("cat-old", "Archive", &[]),
        ],
    )
}

impl Screen {
    /// Settles with the core answering the layout read with `view`.
    fn settle_layout(&mut self, view: &ProjectLayoutView) -> Vec<Action> {
        let view = view.clone();
        self.settle_with(&move |query, reply| {
            if matches!(query, WorkspaceQuery::GetProjectLayout {}) {
                *reply = WorkspaceReply::ProjectLayout(Box::new(view.clone()));
            }
        })
    }

    /// The layout the person's last edit sent, with the core answering reads from `view`.
    fn layout_sent(
        &mut self,
        view: &ProjectLayoutView,
    ) -> Option<workbench_protocol::namespaces::workspace::SetProjectLayout> {
        self.serve_layout(Ok(view))
    }

    /// Runs frames, the core answering the layout read as `layout` says and the rest from the
    /// fixture; returns the layout an edit sent, if one was.
    fn serve_layout(
        &mut self,
        layout: Result<&ProjectLayoutView, FeatureError>,
    ) -> Option<workbench_protocol::namespaces::workspace::SetProjectLayout> {
        for _ in 0..16 {
            self.harness.run_steps(1);
            while let Ok(action) = self.actions.try_recv() {
                match action {
                    Action::Feature(FeatureAction {
                        feature: FeatureId::Workspace,
                        tag,
                        request: FeatureRequest::Query(Query::Workspace(query)),
                    }) => {
                        let reply = match &query {
                            WorkspaceQuery::GetProjectLayout {} => {
                                FeatureReply::Query(layout.clone().map(|view| {
                                    QueryReply::Workspace(WorkspaceReply::ProjectLayout(Box::new(
                                        view.clone(),
                                    )))
                                }))
                            }
                            _ => FeatureReply::Query(Ok(QueryReply::Workspace(answer(&query)))),
                        };
                        let mut shared = self.shared.lock().unwrap();
                        shared.features.reply(FeatureId::Workspace, tag, reply);
                    }
                    Action::Feature(FeatureAction {
                        request:
                            FeatureRequest::Command(Command::Workspace(
                                WorkspaceCommand::SetProjectLayout(layout),
                            )),
                        ..
                    }) => return Some(layout),
                    _ => {}
                }
            }
        }
        None
    }

    fn center(&self, label: &str) -> egui::Pos2 {
        self.harness.get_by_label(label).rect().center()
    }

    fn press_at(&mut self, pos: egui::Pos2) {
        self.harness.event(egui::Event::PointerMoved(pos));
        self.harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        self.harness.run_steps(2);
    }

    /// Moves in steps larger than the pointer's click distance.
    fn move_to(&mut self, to: egui::Pos2, from: egui::Pos2) {
        for step in 1..=6 {
            let pos = from + (to - from) * (step as f32 / 6.0);
            self.harness.event(egui::Event::PointerMoved(pos));
            self.harness.run_steps(1);
        }
        self.harness.run_steps(2);
    }

    fn release_at(&mut self, pos: egui::Pos2) {
        self.harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        self.harness.run_steps(2);
    }

    fn drag(&mut self, from: egui::Pos2, to: egui::Pos2) {
        self.press_at(from);
        self.move_to(to, from);
        self.release_at(to);
    }
}

fn projects_screen(view: &ProjectLayoutView) -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    // A change of the shared sidebar makes it list the projects and read their layout.
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(2),
        }));
    screen.settle_layout(view);
    screen.harness.run_steps(2);
    screen
}

// Given: the Projects tab
// Then: the sort menu is gone, and a New category button is offered instead
#[test]
fn the_toolbar_has_no_sort_menu_and_offers_a_new_category() {
    let screen = projects_screen(&layout_view(&[], &[]));
    assert!(screen.harness.query_by_label("Sort projects").is_none());
    screen.harness.get_by_label("New category");
}

// Given: a layout with two categories, one empty
// Then: both headings show, the project outside any category comes first, the empty category says
//       so, and a heading folds and unfolds its projects
#[test]
fn headings_fold_their_projects_and_an_empty_category_says_so() {
    let mut screen = projects_screen(&two_categories());
    screen.capture("categories");
    screen.harness.get_by_label("Category Work");
    screen.harness.get_by_label("Category Archive");
    screen
        .harness
        .get_by_label("No projects \u{b7} drag one here");
    let (website, work) = (screen.center("website").y, screen.center("Category Work").y);
    assert!(
        website < work,
        "the uncategorized project is above the first heading"
    );
    screen.harness.get_by_label("Collapse threads of evorch");

    screen.harness.get_by_label("Category Work").click();
    screen.harness.run_steps(2);
    assert!(
        screen
            .harness
            .query_by_label("Collapse threads of evorch")
            .is_none()
    );
    screen.capture("categories-folded");
    let collapsed = screen
        .shared
        .lock()
        .unwrap()
        .features
        .workspace()
        .unwrap()
        .collapsed_categories();
    assert_eq!(collapsed, ["cat-work"]);
    screen.harness.get_by_label("Category Work").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Collapse threads of evorch");
}

// Given: a project's menu
// When: Move to > Archive is chosen
// Then: the layout sent puts the project at the end of Archive and quotes the revision read
#[test]
fn a_project_menu_moves_it_to_a_category() {
    // Not "Archive": the thread rows have a button of that name.
    let view = layout_view(
        &["proj-2"],
        &[
            ("cat-work", "Work", &["proj-1"]),
            ("cat-old", "Parked", &[]),
        ],
    );
    let mut screen = projects_screen(&view);
    screen.harness.get_by_label("website").click_secondary();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Move to").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Parked").click();
    screen.harness.run_steps(2);
    let sent = screen.layout_sent(&view).expect("a layout was sent");
    assert_eq!(sent.expected_revision, Revision(4));
    assert!(sent.uncategorized.is_empty());
    assert_eq!(sent.categories[1].id.as_deref(), Some("cat-old"));
    assert_eq!(
        sent.categories[1].projects,
        [ProjectId::new("proj-2").unwrap()]
    );
}

// Given: the project at the end of a category
// Then: Move down is off for it, and Move up swaps it with the project above
#[test]
fn move_up_and_down_stop_at_the_ends() {
    let view = layout_view(&["proj-1", "proj-2"], &[]);
    let mut screen = projects_screen(&view);
    screen.harness.get_by_label("website").click_secondary();
    screen.harness.run_steps(2);
    assert!(
        screen
            .harness
            .get_by_label("Move down")
            .accesskit_node()
            .is_disabled()
    );
    screen.harness.get_by_label("Move up").click();
    screen.harness.run_steps(2);
    let sent = screen.layout_sent(&view).expect("a layout was sent");
    let ids: Vec<_> = sent.uncategorized.iter().map(|p| p.as_str()).collect();
    assert_eq!(ids, ["proj-2", "proj-1"]);
}

// Given: a project dragged by its name
// When: it is let go over the empty category's row
// Then: it is sent at the end of that category, and the sidebar shows the draft meanwhile
#[test]
fn dragging_a_project_onto_a_category_moves_it() {
    let view = two_categories();
    let mut screen = projects_screen(&view);
    let (from, to) = (
        screen.center("website"),
        screen.center("No projects \u{b7} drag one here"),
    );
    screen.press_at(from);
    screen.move_to(to, from);
    screen.capture("categories-dragging");
    screen.release_at(to);
    let sent = screen.layout_sent(&view).expect("a layout was sent");
    assert!(sent.uncategorized.is_empty());
    assert_eq!(
        sent.categories[1].projects,
        [ProjectId::new("proj-2").unwrap()]
    );
}

// Given: a drag in progress
// When: Escape is pressed and the button let go
// Then: nothing is sent
#[test]
fn escape_cancels_a_drag() {
    let view = two_categories();
    let mut screen = projects_screen(&view);
    let (from, to) = (
        screen.center("website"),
        screen.center("No projects \u{b7} drag one here"),
    );
    screen.press_at(from);
    screen.move_to(to, from);
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(2);
    screen.release_at(to);
    assert!(screen.layout_sent(&view).is_none());
}

// Given: a drag let go beyond the sidebar
// Then: nothing is sent
#[test]
fn letting_go_outside_the_sidebar_cancels_a_drag() {
    let view = two_categories();
    let mut screen = projects_screen(&view);
    let from = screen.center("website");
    screen.press_at(from);
    screen.move_to(egui::pos2(900.0, 400.0), from);
    screen.release_at(egui::pos2(900.0, 400.0));
    assert!(screen.layout_sent(&view).is_none());
}

// Given: a project dropped back where it is
// Then: nothing is sent
#[test]
fn dropping_a_project_where_it_is_sends_nothing() {
    let view = layout_view(&["proj-1", "proj-2"], &[]);
    let mut screen = projects_screen(&view);
    let from = screen.center("evorch");
    let near = from + egui::vec2(0.0, 12.0);
    screen.press_at(from);
    screen.move_to(near, from);
    screen.release_at(near);
    assert!(screen.layout_sent(&view).is_none());
}

// Given: a category dragged by its heading
// When: it is let go above the first heading
// Then: the categories are sent in the new order
#[test]
fn dragging_a_heading_moves_the_category() {
    let view = two_categories();
    let mut screen = projects_screen(&view);
    let (from, to) = (
        screen.center("Category Archive"),
        screen.center("Category Work") - egui::vec2(0.0, 14.0),
    );
    screen.drag(from, to);
    let sent = screen.layout_sent(&view).expect("a layout was sent");
    let ids: Vec<_> = sent
        .categories
        .iter()
        .map(|c| c.id.clone().unwrap())
        .collect();
    assert_eq!(ids, ["cat-old", "cat-work"]);
}

// Given: a heading's menu
// When: Rename category… is chosen and a name typed
// Then: the layout sent holds the new name for that category
#[test]
fn a_heading_menu_renames_its_category() {
    let view = two_categories();
    let mut screen = projects_screen(&view);
    screen
        .harness
        .get_by_label("Category Work")
        .click_secondary();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Rename category…").click();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("Add project")
        .type_text("Clients");
    screen.harness.key_press(egui::Key::Enter);
    screen.harness.run_steps(3);
    let sent = screen.layout_sent(&view).expect("a layout was sent");
    assert_eq!(sent.categories[0].name, "Clients");
    assert_eq!(sent.categories[0].id.as_deref(), Some("cat-work"));
}

// Given: the toolbar's New category button
// When: a name is typed and confirmed
// Then: a category without an id is sent after the others
#[test]
fn new_category_names_it_in_place_and_sends_it_without_an_id() {
    let view = two_categories();
    let mut screen = projects_screen(&view);
    screen.harness.get_by_label("New category").click();
    screen.harness.run_steps(6);
    screen
        .harness
        .get_by_label("Add project")
        .type_text("Clients");
    screen.harness.key_press(egui::Key::Enter);
    screen.harness.run_steps(3);
    let sent = screen.layout_sent(&view).expect("a layout was sent");
    let last = sent.categories.last().unwrap();
    assert_eq!((last.id.clone(), last.name.as_str()), (None, "Clients"));
    assert_eq!(sent.categories.len(), 3);
}

// Given: a project that is in a category
// When: Move to > that category is chosen
// Then: nothing is sent, the project keeps its place
#[test]
fn moving_a_project_to_where_it_is_sends_nothing() {
    let view = layout_view(&["proj-1", "proj-2"], &[("cat-work", "Work", &[])]);
    let mut screen = projects_screen(&view);
    screen.harness.get_by_label("evorch").click_secondary();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Move to").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Uncategorized").click();
    screen.harness.run_steps(2);
    assert!(screen.layout_sent(&view).is_none());
}

// Given: every project is in a category and the first heading is folded
// When: a project is let go on the heading, at its top and in the middle
// Then: it goes into that category
#[test]
fn a_folded_first_heading_takes_what_is_dropped_on_it() {
    let view = layout_view(
        &[],
        &[
            ("cat-work", "Work", &["proj-1"]),
            ("cat-old", "Parked", &["proj-2"]),
        ],
    );
    for inside in [2.0, 12.0] {
        let mut screen = projects_screen(&view);
        screen.harness.get_by_label("Category Work").click();
        screen.harness.run_steps(2);
        let heading = screen.harness.get_by_label("Category Work").rect();
        let from = screen.center("website");
        screen.drag(from, egui::pos2(heading.center().x, heading.top() + inside));
        let sent = screen.layout_sent(&view).expect("a layout was sent");
        assert!(
            sent.uncategorized.is_empty(),
            "inside the heading, at {inside}"
        );
        let ids: Vec<_> = sent.categories[0]
            .projects
            .iter()
            .map(|p| p.as_str())
            .collect();
        assert_eq!(ids, ["proj-1", "proj-2"]);
    }
}

// Given: every project is in a category and the first heading is folded
// When: a project is let go just above the heading
// Then: it goes to the end of the uncategorized
#[test]
fn above_a_folded_first_heading_is_the_uncategorized() {
    let view = layout_view(
        &[],
        &[
            ("cat-work", "Work", &["proj-1"]),
            ("cat-old", "Parked", &["proj-2"]),
        ],
    );
    let mut screen = projects_screen(&view);
    screen.harness.get_by_label("Category Work").click();
    screen.harness.run_steps(2);
    let heading = screen.harness.get_by_label("Category Work").rect();
    let from = screen.center("website");
    screen.drag(from, egui::pos2(heading.center().x, heading.top() - 8.0));
    let sent = screen.layout_sent(&view).expect("a layout was sent");
    let ids: Vec<_> = sent.uncategorized.iter().map(|p| p.as_str()).collect();
    assert_eq!(ids, ["proj-2"]);
}

// What the drop of a project or a category at `dy` from the top edge of the heading `heading`
// sends: the layout, or nothing.
fn dropped_at(
    view: &ProjectLayoutView,
    fold: &[&str],
    held: &str,
    heading: &str,
    dy: f32,
) -> Option<workbench_protocol::namespaces::workspace::SetProjectLayout> {
    let mut screen = projects_screen(view);
    for name in fold {
        screen.harness.get_by_label(name).click();
        screen.harness.run_steps(2);
    }
    let bar = screen.harness.get_by_label(heading).rect();
    let from = screen.center(held);
    screen.drag(from, egui::pos2(bar.center().x, bar.top() + dy));
    screen.layout_sent(view)
}

fn names(ids: &[ProjectId]) -> Vec<&str> {
    ids.iter().map(|p| p.as_str()).collect()
}

// Given: every project is in a category, the first heading folded or open, with or without
//        projects: the places above it, on it and beyond the list
// When: a project is let go at each of them
// Then: above the heading, inside the place kept for it, it becomes uncategorized; on the
//       heading, its top edge included, it goes to that category; above the list nothing is sent
#[test]
fn a_project_dropped_around_the_first_heading_goes_where_the_pointer_is() {
    let filled = layout_view(
        &[],
        &[
            ("cat-work", "Work", &["proj-1"]),
            ("cat-old", "Parked", &["proj-2"]),
        ],
    );
    let empty = layout_view(
        &[],
        &[
            ("cat-work", "Work", &[]),
            ("cat-old", "Parked", &["proj-1", "proj-2"]),
        ],
    );
    // The layout, the headings folded, the project held.
    for (view, fold, held) in [
        (&filled, vec!["Category Work"], "website"),
        (&filled, vec![], "website"),
        (&empty, vec![], "website"),
    ] {
        for dy in [-1.0, -10.0, -20.0] {
            let sent = dropped_at(view, &fold, held, "Category Work", dy)
                .unwrap_or_else(|| panic!("{fold:?} {dy}: nothing sent"));
            assert_eq!(names(&sent.uncategorized), ["proj-2"], "{fold:?} {dy}");
        }
        for dy in [0.0, 2.0, 12.0, 24.0] {
            let sent = dropped_at(view, &fold, held, "Category Work", dy)
                .unwrap_or_else(|| panic!("{fold:?} {dy}: nothing sent"));
            assert!(sent.uncategorized.is_empty(), "{fold:?} {dy}");
            let work = names(&sent.categories[0].projects);
            assert!(work.contains(&"proj-2"), "{fold:?} {dy}: {work:?}");
        }
        // Over the toolbar, past the list.
        let beyond = dropped_at(view, &fold, held, "Category Work", -45.0);
        assert!(
            beyond.is_none(),
            "{fold:?}: {:?}",
            beyond.map(|b| b.uncategorized)
        );
    }
}

// Given: the first heading is open with its only project
// When: that project is let go on the heading
// Then: nothing is sent: it stays, and is not given to the place above
#[test]
fn dropping_a_project_on_its_own_heading_sends_nothing() {
    let view = layout_view(
        &[],
        &[
            ("cat-work", "Work", &["proj-1"]),
            ("cat-old", "Parked", &["proj-2"]),
        ],
    );
    for dy in [0.0, 2.0, 12.0] {
        assert!(dropped_at(&view, &[], "evorch", "Category Work", dy).is_none());
    }
}

// Given: an open category with nothing in it after another category
// When: a project is let go on its heading
// Then: it goes into that category, not to the end of the one before
#[test]
fn dropping_on_the_heading_of_an_empty_category_goes_into_it() {
    let view = layout_view(
        &["proj-1"],
        &[("cat-a", "Alpha", &[]), ("cat-b", "Beta", &["proj-2"])],
    );
    let sent = dropped_at(&view, &[], "evorch", "Category Beta", 2.0);
    assert_eq!(
        names(&sent.unwrap().categories[1].projects),
        ["proj-1", "proj-2"]
    );
    let view = layout_view(
        &["proj-1"],
        &[("cat-a", "Alpha", &[]), ("cat-b", "Beta", &[])],
    );
    let sent = dropped_at(&view, &[], "evorch", "Category Beta", 2.0).unwrap();
    assert!(sent.categories[0].projects.is_empty());
    assert_eq!(names(&sent.categories[1].projects), ["proj-1"]);
}

// Given: a category dragged by its heading
// When: it is let go on the place above the first heading, and over the toolbar
// Then: the first moves it to the front; the second sends nothing
#[test]
fn a_category_let_go_over_the_toolbar_stays_where_it_was() {
    let view = layout_view(
        &[],
        &[
            ("cat-work", "Work", &["proj-1"]),
            ("cat-old", "Parked", &["proj-2"]),
        ],
    );
    let sent = dropped_at(&view, &[], "Category Parked", "Category Work", -8.0).unwrap();
    let ids: Vec<_> = sent
        .categories
        .iter()
        .map(|c| c.id.clone().unwrap())
        .collect();
    assert_eq!(ids, ["cat-old", "cat-work"]);
    assert!(dropped_at(&view, &[], "Category Parked", "Category Work", -45.0).is_none());
}

// Given: nothing above the first heading but the place kept for the Uncategorized
// When: a drag starts and the pointer reaches that place
// Then: no row has moved, and the drop makes the project uncategorized
#[test]
fn the_place_for_the_uncategorized_is_kept_free_and_marked_when_aimed_at() {
    let view = layout_view(
        &[],
        &[
            ("cat-work", "Work", &["proj-1"]),
            ("cat-old", "Parked", &["proj-2"]),
        ],
    );
    let mut screen = projects_screen(&view);
    let before = screen.harness.get_by_label("Category Work").rect();
    let from = screen.center("website");
    screen.press_at(from);
    let to = egui::pos2(before.center().x, before.top() - 8.0);
    screen.move_to(to, from);
    assert_eq!(screen.harness.get_by_label("Category Work").rect(), before);
    screen.capture("categories-uncategorized-place");
    screen.release_at(to);
    let sent = screen.layout_sent(&view).expect("a layout was sent");
    assert_eq!(names(&sent.uncategorized), ["proj-2"]);
}

// Given: a list longer than the sidebar, scrolled to its top
// When: New category is pressed
// Then: the name field is brought into view
#[test]
fn the_new_category_field_is_scrolled_into_view() {
    let view = layout_view(&["proj-2"], &[("cat-work", "Work", &["proj-1"])]);
    let mut screen = screen(egui::vec2(1440.0, 360.0));
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(2),
        }));
    screen.settle_layout(&view);
    screen.harness.run_steps(2);
    let field =
        egui::Rect::from_min_size(egui::Pos2::ZERO, screen.harness.ctx.content_rect().size());
    screen.harness.get_by_label("New category").click();
    screen.harness.run_steps(6);
    let rect = screen
        .harness
        .get_all_by_role(egui::accesskit::Role::TextInput)
        .find(|node| node.accesskit_node().is_focused())
        .expect("the name field has the focus")
        .rect();
    assert!(field.contains_rect(rect), "{rect:?} is outside {field:?}");
}

// Given: a category with a project in it
// When: Delete category is chosen, then confirmed
// Then: the category is asked about first, its projects go to the end of the uncategorized
#[test]
fn deleting_a_category_with_projects_asks_first_and_moves_them_out() {
    let view = two_categories();
    let mut screen = projects_screen(&view);
    screen
        .harness
        .get_by_label("Category Work")
        .click_secondary();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Delete category").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label_contains("Delete “Work”?");
    assert!(
        screen.layout_sent(&view).is_none(),
        "nothing before the confirmation"
    );
    screen.capture("categories-delete");
    screen.harness.get_by_label("Delete category").click();
    screen.harness.run_steps(2);
    let sent = screen.layout_sent(&view).expect("a layout was sent");
    let uncategorized: Vec<_> = sent.uncategorized.iter().map(|p| p.as_str()).collect();
    assert_eq!(uncategorized, ["proj-2", "proj-1"]);
    assert_eq!(sent.categories.len(), 1);
}

// Given: a core that cannot read the saved order
// Then: the reason is shown above the list and the projects are still listed
#[test]
fn an_unreadable_order_is_shown_and_the_projects_stay_listed() {
    let mut view = layout_view(&[], &[]);
    view.unreadable = Some("a category id repeats".into());
    let screen = projects_screen(&view);
    screen
        .harness
        .get_by_label_contains("Saved project order could not be read");
    screen.harness.get_by_label("evorch");
    screen.harness.get_by_label("website");
}

mod web {
    use super::*;
    use crate::core_client::web_shell::{Route, WebShell};

    const DESKTOP: egui::Vec2 = egui::vec2(1280.0, 800.0);
    const PHONE: egui::Vec2 = egui::vec2(390.0, 800.0);

    fn changed(screen: &Screen) {
        screen
            .shared
            .lock()
            .unwrap()
            .features
            .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
                revision: Revision(2),
            }));
    }

    fn web_screen(
        size: egui::Vec2,
        web: WebShell,
        layout: Result<&ProjectLayoutView, FeatureError>,
    ) -> Screen {
        let mut screen = super::super::web_shell::web_screen(size, web);
        changed(&screen);
        screen.serve_layout(layout);
        screen.harness.run_steps(3);
        screen
    }

    // Given: the Web dock (a mouse) with two categories
    // Then: the headings are drawn, and a project dragged onto a heading is sent to the top of it
    #[test]
    fn the_web_dock_edits_the_layout() {
        let view = two_categories();
        let mut screen = web_screen(DESKTOP, WebShell::default(), Ok(&view));
        screen.capture("web-dock-categories");
        screen.harness.get_by_label("Category Work");
        let (from, to) = (screen.center("website"), screen.center("Category Work"));
        screen.drag(from, to);
        let sent = screen.layout_sent(&view).expect("a layout was sent");
        let ids: Vec<_> = sent.categories[0]
            .projects
            .iter()
            .map(|p| p.as_str())
            .collect();
        assert_eq!(ids, ["proj-2", "proj-1"]);
    }

    // Given: the Web dock on a finger
    // Then: the project cannot be dragged, though the headings still fold
    #[test]
    fn a_finger_drags_nothing_in_the_web_dock() {
        let view = two_categories();
        let mut screen = web_screen(
            DESKTOP,
            WebShell::default().with_coarse_pointer(true),
            Ok(&view),
        );
        let (from, to) = (screen.center("website"), screen.center("Category Work"));
        screen.drag(from, to);
        assert!(screen.layout_sent(&view).is_none());
        screen.harness.get_by_label("Category Work").click();
        screen.harness.run_steps(2);
        assert!(
            screen
                .harness
                .query_by_label("Collapse threads of evorch")
                .is_none()
        );
    }

    // Given: the one-column Web whose layout cannot be read
    // Then: the reason is shown above the projects, which are all listed, and a tap on one opens
    //       its threads
    #[test]
    fn the_compact_web_says_when_the_order_cannot_be_read_and_lists_the_projects() {
        let mut screen = web_screen(
            PHONE,
            WebShell::default(),
            Err(FeatureError::new("storage failed")),
        );
        screen.capture("web-phone-categories-unreadable");
        screen
            .harness
            .get_by_label_contains("Could not read the project order: storage failed");
        screen.harness.get_by_label_contains("website, ");
        screen.harness.get_by_label_contains("evorch, ").click();
        screen.serve_layout(Err(FeatureError::new("storage failed")));
        assert_eq!(
            screen.harness.state_mut().take_web_hash().as_deref(),
            Some("#/p/proj-1")
        );
    }

    // Given: the one-column Web and a layout the core cannot use
    // Then: the core's reason is shown
    #[test]
    fn the_compact_web_tells_an_unreadable_saved_order() {
        let mut view = layout_view(&[], &[]);
        view.unreadable = Some("a category id repeats".into());
        let screen = web_screen(PHONE, WebShell::default(), Ok(&view));
        screen
            .harness
            .get_by_label_contains("Saved project order could not be read");
    }

    // Given: the one-column Web with categories
    // Then: the projects are listed in the sidebar's order, each with its category's name
    #[test]
    fn the_compact_web_lists_projects_in_the_sidebars_order_with_their_category() {
        let view = two_categories();
        let mut screen = web_screen(PHONE, WebShell::default(), Ok(&view));
        screen.capture("web-phone-categories");
        let (website, evorch) = (
            screen
                .harness
                .get_by_label_contains("website, ")
                .rect()
                .center()
                .y,
            screen
                .harness
                .get_by_label_contains("evorch, ")
                .rect()
                .center()
                .y,
        );
        assert!(website < evorch);
        screen.harness.get_by_label("Work");
        let _ = Route::Decisions;
    }

    // Given: the question before a category is deleted, open in the Web dock
    // When: the window narrows to the one-column screen and widens again
    // Then: the question is not drawn on the one-column screen and is gone for good
    #[test]
    fn the_delete_question_does_not_outlive_the_list_it_was_asked_in() {
        let view = two_categories();
        let mut screen = web_screen(DESKTOP, WebShell::default(), Ok(&view));
        screen
            .harness
            .get_by_label("Category Work")
            .click_secondary();
        screen.harness.run_steps(2);
        screen.harness.get_by_label("Delete category").click();
        screen.harness.run_steps(3);
        screen.harness.get_by_label_contains("Delete “Work”?");
        screen.harness.set_size(PHONE);
        screen.harness.run_steps(3);
        assert!(
            screen
                .harness
                .query_by_label_contains("Delete “Work”?")
                .is_none()
        );
        screen.harness.set_size(DESKTOP);
        screen.harness.run_steps(3);
        assert!(
            screen
                .harness
                .query_by_label_contains("Delete “Work”?")
                .is_none()
        );
    }

    #[test]
    fn resizing_the_web_dock_does_not_create_an_unnamed_category() {
        let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
        let view = two_categories();
        let wide = egui::vec2(1200.0, 800.0);
        let narrow = egui::vec2(700.0, 800.0);
        let mut screen = web_screen(wide, WebShell::default(), Ok(&view));

        screen.harness.get_by_label("New category").click();
        screen.harness.run();
        assert_eq!(dom.focused().as_deref(), Some("category-name"));
        assert_eq!(dom.value("category-name"), "");
        screen.harness.set_size(narrow);
        assert!(screen.layout_sent(&view).is_none());
        assert!(!dom.is_visible("category-name"));
        screen.harness.set_size(wide);
        assert!(screen.layout_sent(&view).is_none());
        assert!(dom.is_visible("category-name"));
        assert_eq!(dom.focused().as_deref(), Some("category-name"));
        assert_eq!(dom.value("category-name"), "");

        dom.set_value("category-name", "Later");
        dom.press_submit("category-name");
        let sent = screen
            .layout_sent(&view)
            .expect("Enter creates the category");
        assert!(
            sent.categories
                .iter()
                .any(|category| category.name == "Later")
        );
    }

    #[test]
    fn a_suspended_category_does_not_take_focus_back_from_the_composer() {
        let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
        let view = two_categories();
        let wide = egui::vec2(1200.0, 800.0);
        let narrow = egui::vec2(700.0, 800.0);
        let route = Route::Conversation(workbench_protocol::ids::ThreadId::new("thr-1").unwrap());
        let mut screen = web_screen(wide, WebShell::default().with_route(route), Ok(&view));

        screen.harness.get_by_label("New category").click();
        screen.harness.run();
        assert_eq!(dom.focused().as_deref(), Some("category-name"));
        dom.set_value("category-name", "My category draft");
        let requested = || {
            dom.focus_requests()
                .iter()
                .filter(|key| key.as_str() == "category-name")
                .count()
        };
        let before = requested();

        screen.harness.set_size(narrow);
        assert!(screen.layout_sent(&view).is_none());
        assert!(!dom.is_visible("category-name"));
        dom.type_text("composer", "hello");
        screen.harness.run();
        screen.harness.set_size(wide);
        assert!(screen.layout_sent(&view).is_none());

        assert_eq!(requested(), before);
        assert_eq!(dom.focused().as_deref(), Some("composer"));
        assert_eq!(dom.value("category-name"), "My category draft");
        assert_eq!(dom.value("composer"), "hello");
        dom.type_text("category-name", " finished");
        dom.press_submit("category-name");
        let sent = screen
            .layout_sent(&view)
            .expect("Enter creates the category");
        assert!(
            sent.categories
                .iter()
                .any(|category| category.name == "My category draft finished")
        );
        assert!(screen.layout_sent(&view).is_none());
    }

    // Given: a category with a long name on the one-column screen
    // Then: the project's name keeps its width, the category is cut to what is left
    #[test]
    fn the_compact_web_keeps_the_project_name_ahead_of_the_category() {
        let view = layout_view(
            &[],
            &[(
                "cat-long",
                "A very long and descriptive category name",
                &["proj-1", "proj-2"],
            )],
        );
        let screen = web_screen(PHONE, WebShell::default(), Ok(&view));
        // The row and the name inside it both answer to the name; the name is the narrow one.
        let name = screen
            .harness
            .get_all_by_label("evorch")
            .map(|node| node.rect().width())
            .fold(f32::MAX, f32::min);
        assert!(name >= 40.0, "the name is {name}px wide");
    }

    // Given: a layout too large for the core to give
    // Then: its words are shown on the one-column screen too
    #[test]
    fn the_compact_web_shows_the_limit_refusal() {
        let limit = FeatureError::new("2049 projects; at most 2048")
            .with_code(workbench_protocol::errors::ErrorCode::LimitExceeded);
        let screen = web_screen(PHONE, WebShell::default(), Err(limit));
        screen.harness.get_by_label("2049 projects; at most 2048");
        screen.harness.get_by_label_contains("evorch, ");
    }
}
