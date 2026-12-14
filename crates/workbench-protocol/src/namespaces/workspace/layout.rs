//! The order and categories of the sidebar's projects (`get_project_layout`,
//! `set_project_layout`).
//!
//! One layout is shared by every client of the core. It names projects only: it
//! never registers one and never changes trust or directories. A client edits the
//! whole layout and quotes the `revision` it was read at; the core answers
//! `conflict` when the layout changed since.
use crate::{
    ids::ProjectId,
    limits::MAX_NAME_BYTES,
    validation::{ValidationError, check_bytes, check_count, check_line},
    wire::Revision,
};
use serde::{Deserialize, Serialize};

/// Most categories a layout may hold.
pub const MAX_PROJECT_CATEGORIES: usize = 128;
/// Most projects a layout lists (the projects the core lists in all).
pub const MAX_LAYOUT_PROJECTS: usize = 2048;
/// Longest category id.
pub const MAX_CATEGORY_ID_BYTES: usize = 64;
/// Longest reason an unreadable layout is explained with.
pub const MAX_LAYOUT_REASON_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCategoryView {
    pub id: String,
    pub name: String,
    pub projects: Vec<ProjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectLayoutView {
    /// Listed first, with no heading.
    pub uncategorized: Vec<ProjectId>,
    pub categories: Vec<ProjectCategoryView>,
    /// What `set_project_layout` quotes.
    pub revision: Revision,
    /// Why the saved layout is not used: it could not be understood, so the
    /// projects are listed by name until a new order is saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<String>,
}

impl ProjectLayoutView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("categories", self.categories.len(), MAX_PROJECT_CATEGORIES)?;
        check_count(
            "projects",
            self.uncategorized.len()
                + self
                    .categories
                    .iter()
                    .map(|category| category.projects.len())
                    .sum::<usize>(),
            MAX_LAYOUT_PROJECTS,
        )?;
        for category in &self.categories {
            check_line("id", &category.id, MAX_CATEGORY_ID_BYTES, false)?;
            check_line("name", &category.name, MAX_NAME_BYTES, false)?;
        }
        match &self.unreadable {
            Some(reason) => check_bytes("unreadable", reason, MAX_LAYOUT_REASON_BYTES, true),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCategoryInput {
    /// The id of a saved category; absent for a new one, which the core names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub projects: Vec<ProjectId>,
}

/// Replace the whole layout. Projects the core does not list are dropped; a listed
/// project the command leaves out goes to the end of the uncategorized ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetProjectLayout {
    pub uncategorized: Vec<ProjectId>,
    pub categories: Vec<ProjectCategoryInput>,
    /// The `revision` of the `get_project_layout` the edit was made on.
    pub expected_revision: Revision,
}

impl SetProjectLayout {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("categories", self.categories.len(), MAX_PROJECT_CATEGORIES)?;
        check_count(
            "projects",
            self.uncategorized.len()
                + self
                    .categories
                    .iter()
                    .map(|category| category.projects.len())
                    .sum::<usize>(),
            MAX_LAYOUT_PROJECTS,
        )?;
        for category in &self.categories {
            if let Some(id) = &category.id {
                check_line("id", id, MAX_CATEGORY_ID_BYTES, false)?;
            }
            check_line("name", &category.name, MAX_NAME_BYTES, false)?;
        }
        Ok(())
    }
}
