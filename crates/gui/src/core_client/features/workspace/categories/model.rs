//! The arrangement of the project list into categories, as plain values: how the sidebar
//! shows the core's layout and how an edit changes a copy of it.
//!
//! Nothing here reads or sends anything. An edit is made on a [`Layout`] that holds every id
//! the core sent (not only the ones that are listed or shown), so the ones that are not shown
//! stay where they are. A place is named by a neighbour, never by an index, so an edit means the
//! same thing on the copy as on the screen it was made from.
use std::collections::BTreeSet;
use workbench_protocol::{ids::ProjectId, views::ProjectSummary};

/// The ids of categories that were made here and that the core has not numbered yet.
pub const NEW_PREFIX: &str = "~new-";

/// A category with the projects in it, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Category {
    pub id: String,
    pub name: String,
    pub projects: Vec<ProjectId>,
}

/// The categories in order, and the projects that are in none of them (shown first, with no
/// heading). Every project is in at most one of the lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    pub uncategorized: Vec<ProjectId>,
    pub categories: Vec<Category>,
}

/// A list of projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section {
    Uncategorized,
    /// The category with this id.
    Category(String),
}

/// Where a project goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Before another project. The section is where it goes if that project is not in the layout.
    Before(ProjectId, Section),
    /// At the end of a section.
    End(Section),
}

/// Where a category goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatPlace {
    /// Before another category (the category with this id).
    Before(String),
    End,
}

/// What may be dragged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragItem {
    Project(ProjectId),
    Category(String),
}

/// What a drop at a place does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drop {
    Project(Place),
    Category(CatPlace),
}

impl Layout {
    /// The section `project` is in.
    pub fn section_of(&self, project: &ProjectId) -> Option<Section> {
        if self.uncategorized.contains(project) {
            return Some(Section::Uncategorized);
        }
        self.categories
            .iter()
            .find(|category| category.projects.contains(project))
            .map(|category| Section::Category(category.id.clone()))
    }

    pub fn category(&self, id: &str) -> Option<&Category> {
        self.categories.iter().find(|category| category.id == id)
    }

    fn list_mut(&mut self, section: &Section) -> &mut Vec<ProjectId> {
        let index = match section {
            Section::Uncategorized => None,
            Section::Category(id) => self
                .categories
                .iter()
                .position(|category| category.id == *id),
        };
        match index {
            Some(index) => &mut self.categories[index].projects,
            None => &mut self.uncategorized,
        }
    }

    fn remove_project(&mut self, project: &ProjectId) {
        self.uncategorized.retain(|p| p != project);
        for category in &mut self.categories {
            category.projects.retain(|p| p != project);
        }
    }

    /// Moves `project` to `place`. A project the layout does not hold is inserted.
    pub fn move_project(&mut self, project: &ProjectId, place: &Place) {
        if matches!(place, Place::Before(target, _) if target == project) {
            return;
        }
        self.remove_project(project);
        match place {
            Place::End(section) => self.list_mut(section).push(project.clone()),
            Place::Before(target, fallback) => {
                let at = std::iter::once(&mut self.uncategorized)
                    .chain(self.categories.iter_mut().map(|c| &mut c.projects))
                    .find_map(|list| {
                        let index = list.iter().position(|p| p == target)?;
                        Some((list, index))
                    });
                match at {
                    Some((list, index)) => list.insert(index, project.clone()),
                    None => self.list_mut(fallback).push(project.clone()),
                }
            }
        }
    }

    /// Moves the category `id` to `place`.
    pub fn move_category(&mut self, id: &str, place: &CatPlace) {
        if matches!(place, CatPlace::Before(target) if target == id) {
            return;
        }
        let Some(from) = self.categories.iter().position(|c| c.id == id) else {
            return;
        };
        let category = self.categories.remove(from);
        let at = match place {
            CatPlace::Before(target) => self.categories.iter().position(|c| c.id == *target),
            CatPlace::End => None,
        };
        match at {
            Some(index) => self.categories.insert(index, category),
            None => self.categories.push(category),
        }
    }

    /// A new category at the end, holding `first` when given. Returns its (temporary) id.
    pub fn add_category(&mut self, name: &str, first: Option<&ProjectId>) -> String {
        let next = self
            .categories
            .iter()
            .filter_map(|c| c.id.strip_prefix(NEW_PREFIX)?.parse::<u32>().ok())
            .max()
            .map_or(0, |n| n + 1);
        let id = format!("{NEW_PREFIX}{next}");
        if let Some(project) = first {
            self.remove_project(project);
        }
        self.categories.push(Category {
            id: id.clone(),
            name: name.to_owned(),
            projects: first.into_iter().cloned().collect(),
        });
        id
    }

    pub fn rename_category(&mut self, id: &str, name: &str) {
        if let Some(category) = self.categories.iter_mut().find(|c| c.id == id) {
            category.name = name.to_owned();
        }
    }

    /// Removes the category; its projects go, in their order, to the end of the uncategorized.
    pub fn delete_category(&mut self, id: &str) {
        let Some(at) = self.categories.iter().position(|c| c.id == id) else {
            return;
        };
        let category = self.categories.remove(at);
        self.uncategorized.extend(category.projects);
    }

    /// What dropping `item` at `drop` would make of the layout.
    pub fn dropped(&self, item: &DragItem, drop: &Drop) -> Self {
        let mut layout = self.clone();
        match (item, drop) {
            (DragItem::Project(project), Drop::Project(place)) => {
                layout.move_project(project, place);
            }
            (DragItem::Category(id), Drop::Category(place)) => layout.move_category(id, place),
            _ => {}
        }
        layout
    }
}

/// The projects listed, by name (case-insensitive) and then id: the order of a core that has
/// no saved arrangement.
fn by_name<'a>(listing: &[&'a ProjectSummary]) -> Vec<&'a ProjectSummary> {
    let mut sorted = listing.to_vec();
    sorted.sort_by_cached_key(|project| {
        (
            project.display_name.to_lowercase(),
            project.id.as_str().to_owned(),
        )
    });
    sorted
}

/// What the sidebar shows: `src` (the core's layout, when it was read) cut down to the listed
/// projects. A listed project that `src` does not place goes to the end of the uncategorized,
/// by name; without `src` all of them are there by name. Ids that are not listed are left out
/// here and stay in `src`.
pub fn arrange_display(listing: &[&ProjectSummary], src: Option<&Layout>) -> Layout {
    let listed: BTreeSet<&ProjectId> = listing.iter().map(|project| &project.id).collect();
    let Some(src) = src else {
        return Layout {
            uncategorized: by_name(listing).iter().map(|p| p.id.clone()).collect(),
            categories: Vec::new(),
        };
    };
    let keep = |ids: &[ProjectId]| -> Vec<ProjectId> {
        ids.iter()
            .filter(|id| listed.contains(id))
            .cloned()
            .collect()
    };
    let mut layout = Layout {
        uncategorized: keep(&src.uncategorized),
        categories: src
            .categories
            .iter()
            .map(|category| Category {
                id: category.id.clone(),
                name: category.name.clone(),
                projects: keep(&category.projects),
            })
            .collect(),
    };
    let placed: BTreeSet<ProjectId> = layout
        .uncategorized
        .iter()
        .chain(layout.categories.iter().flat_map(|c| &c.projects))
        .cloned()
        .collect();
    layout.uncategorized.extend(
        by_name(listing)
            .into_iter()
            .filter(|project| !placed.contains(&project.id))
            .map(|project| project.id.clone()),
    );
    layout
}

/// Where Move up (`up`) or Move down puts `project` among the `visible` projects of its
/// section: before the neighbour above, or past the one below. `None` at the end of the list.
pub fn project_step(
    visible: &[ProjectId],
    project: &ProjectId,
    up: bool,
    section: &Section,
) -> Option<Place> {
    let at = visible.iter().position(|p| p == project)?;
    if up {
        let above = visible.get(at.checked_sub(1)?)?;
        Some(Place::Before(above.clone(), section.clone()))
    } else {
        visible.get(at + 1)?;
        Some(match visible.get(at + 2) {
            Some(after) => Place::Before(after.clone(), section.clone()),
            None => Place::End(section.clone()),
        })
    }
}

/// Where Move up or Move down puts the category `id` among `ids`.
pub fn category_step(ids: &[&str], id: &str, up: bool) -> Option<CatPlace> {
    let at = ids.iter().position(|c| *c == id)?;
    if up {
        Some(CatPlace::Before(ids.get(at.checked_sub(1)?)?.to_string()))
    } else {
        ids.get(at + 1)?;
        Some(match ids.get(at + 2) {
            Some(after) => CatPlace::Before((*after).to_owned()),
            None => CatPlace::End,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::wire::Revision;

    fn id(name: &str) -> ProjectId {
        ProjectId::new(name).unwrap()
    }

    fn summary(project: &str, name: &str) -> ProjectSummary {
        ProjectSummary {
            id: id(project),
            display_name: name.into(),
            thread_count: 0,
            revision: Revision(1),
        }
    }

    fn category(cat: &str, projects: &[&str]) -> Category {
        Category {
            id: cat.into(),
            name: cat.to_uppercase(),
            projects: projects.iter().map(|p| id(p)).collect(),
        }
    }

    fn layout(uncategorized: &[&str], categories: Vec<Category>) -> Layout {
        Layout {
            uncategorized: uncategorized.iter().map(|p| id(p)).collect(),
            categories,
        }
    }

    fn ids(list: &[ProjectId]) -> Vec<&str> {
        list.iter().map(ProjectId::as_str).collect()
    }

    #[test]
    fn without_a_layout_the_listing_is_by_name_then_id() {
        let (a, b, c, d) = (
            summary("a", "zeta"),
            summary("b", "Alpha"),
            summary("c", "mid"),
            summary("d", "alpha"),
        );
        let shown = arrange_display(&[&a, &b, &c, &d], None);
        assert_eq!(ids(&shown.uncategorized), ["b", "d", "c", "a"]);
        assert!(shown.categories.is_empty());
    }

    #[test]
    fn the_display_drops_unlisted_ids_and_puts_unplaced_ones_last_by_name() {
        let (a, b, c, d) = (
            summary("a", "A"),
            summary("b", "B"),
            summary("c", "C"),
            summary("d", "D"),
        );
        let src = layout(&["gone", "a"], vec![category("w", &["b", "gone"])]);
        let shown = arrange_display(&[&d, &c, &b, &a], Some(&src));
        assert_eq!(ids(&shown.uncategorized), ["a", "c", "d"]);
        assert_eq!(ids(&shown.categories[0].projects), ["b"]);
        // The source keeps what is not shown.
        assert_eq!(ids(&src.uncategorized), ["gone", "a"]);
    }

    #[test]
    fn a_project_moves_before_a_neighbour_or_to_the_end_of_a_section() {
        let mut l = layout(&["a", "b"], vec![category("w", &["c", "d"])]);
        l.move_project(&id("a"), &Place::Before(id("d"), Section::Uncategorized));
        assert_eq!(ids(&l.uncategorized), ["b"]);
        assert_eq!(ids(&l.categories[0].projects), ["c", "a", "d"]);
        l.move_project(&id("c"), &Place::End(Section::Uncategorized));
        assert_eq!(ids(&l.uncategorized), ["b", "c"]);
        // A project the layout does not hold is inserted.
        l.move_project(&id("z"), &Place::End(Section::Category("w".into())));
        assert_eq!(ids(&l.categories[0].projects), ["a", "d", "z"]);
    }

    #[test]
    fn a_missing_neighbour_or_section_means_the_end_of_the_fallback() {
        let mut l = layout(&["a"], vec![category("w", &["c"])]);
        l.move_project(
            &id("a"),
            &Place::Before(id("nobody"), Section::Category("w".into())),
        );
        assert_eq!(ids(&l.categories[0].projects), ["c", "a"]);
        l.move_project(&id("c"), &Place::End(Section::Category("nope".into())));
        assert_eq!(ids(&l.uncategorized), ["c"]);
        // Before itself changes nothing.
        let before = l.clone();
        l.move_project(&id("c"), &Place::Before(id("c"), Section::Uncategorized));
        assert_eq!(l, before);
    }

    #[test]
    fn categories_move_rename_and_delete_with_their_projects_going_last() {
        let mut l = layout(
            &["a"],
            vec![
                category("x", &["p"]),
                category("y", &["q", "r"]),
                category("z", &[]),
            ],
        );
        l.move_category("z", &CatPlace::Before("x".into()));
        l.move_category("x", &CatPlace::End);
        let order: Vec<_> = l.categories.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(order, ["z", "y", "x"]);
        l.rename_category("y", "Work");
        assert_eq!(l.category("y").unwrap().name, "Work");
        l.delete_category("y");
        assert_eq!(ids(&l.uncategorized), ["a", "q", "r"]);
        assert!(l.category("y").is_none());
    }

    #[test]
    fn a_new_category_takes_its_first_project_from_where_it_was() {
        let mut l = layout(&["a", "b"], vec![category("w", &["c"])]);
        let first = l.add_category("New category", Some(&id("c")));
        let second = l.add_category("Other", None);
        assert_ne!(first, second);
        assert!(first.starts_with(NEW_PREFIX));
        assert_eq!(ids(&l.category(&first).unwrap().projects), ["c"]);
        assert!(l.category("w").unwrap().projects.is_empty());
    }

    #[test]
    fn dropping_in_the_same_place_changes_nothing() {
        let l = layout(&["a", "b"], vec![category("w", &["c", "d"])]);
        let item = DragItem::Project(id("a"));
        let same = [
            Drop::Project(Place::Before(id("b"), Section::Uncategorized)),
            Drop::Project(Place::Before(id("a"), Section::Uncategorized)),
        ];
        for drop in &same {
            assert_eq!(l.dropped(&item, drop), l);
        }
        let end = Drop::Project(Place::End(Section::Uncategorized));
        assert_ne!(l.dropped(&item, &end), l);
        let cat = DragItem::Category("w".into());
        assert_eq!(l.dropped(&cat, &Drop::Category(CatPlace::End)), l);
    }

    #[test]
    fn steps_swap_with_the_visible_neighbour_and_stop_at_the_ends() {
        let visible = [id("a"), id("b"), id("c")];
        let s = Section::Uncategorized;
        assert_eq!(project_step(&visible, &id("a"), true, &s), None);
        assert_eq!(
            project_step(&visible, &id("b"), true, &s),
            Some(Place::Before(id("a"), s.clone()))
        );
        assert_eq!(
            project_step(&visible, &id("a"), false, &s),
            Some(Place::Before(id("c"), s.clone()))
        );
        assert_eq!(
            project_step(&visible, &id("b"), false, &s),
            Some(Place::End(s.clone()))
        );
        assert_eq!(project_step(&visible, &id("c"), false, &s), None);
        let cats = ["x", "y"];
        assert_eq!(category_step(&cats, "x", true), None);
        assert_eq!(category_step(&cats, "x", false), Some(CatPlace::End));
        assert_eq!(
            category_step(&cats, "y", true),
            Some(CatPlace::Before("x".into()))
        );
    }
}
