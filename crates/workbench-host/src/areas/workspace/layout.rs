//! The project layout of the shared sidebar: the order of the projects and their
//! categories (`get_project_layout`, `set_project_layout`).
//!
//! The projects a layout is arranged over are the ones `list_projects` lists (the
//! core's project directory), not only the ones the sidebar registered: a project of
//! the core's launch directory can be placed before it is registered. That set is read
//! from the projection before the sidebar lock is taken, so no lock is held across the
//! two. Nothing here registers a project or changes what a run may reach.
use super::{Applied, Done, Service, WorkspaceRejection, check_expected};
use crate::queries::{revision, text};
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
use workbench_protocol::ids::ProjectId as WireProject;
use workbench_protocol::namespaces::workspace::{
    MAX_LAYOUT_PROJECTS, MAX_LAYOUT_REASON_BYTES, MAX_PROJECT_CATEGORIES, ProjectCategoryView,
    ProjectLayoutView, SetProjectLayout,
};
use workspace_state::{CategoryEdit, LayoutEdit, ProjectId, SidebarDocument, SidebarState};

/// The projects a layout is arranged over, each with the name `list_projects` shows.
pub(super) type Base = Vec<(ProjectId, String)>;

impl Service {
    /// The base as the projection holds it now. Taken before the sidebar lock.
    pub(super) fn layout_base(&self) -> Option<Base> {
        self.source.as_ref()?.project_names()
    }
}

/// The base of a service without a projection: the registered projects, by their saved names.
pub(super) fn fallback_base(sidebar: &SidebarState) -> Base {
    sidebar
        .projects
        .iter()
        .map(|project| (project.id.clone(), project.name.clone()))
        .collect()
}

fn wire(ids: &[ProjectId]) -> Vec<WireProject> {
    ids.iter()
        .filter_map(|id| WireProject::new(id.to_string()).ok())
        .collect()
}

/// What a client lists, or `LimitExceeded` when the projects or categories are
/// more than a layout carries. The saved data is not cut either way.
pub(super) fn view(
    sidebar: &SidebarState,
    base: &Base,
) -> Result<ProjectLayoutView, WorkbenchError> {
    let arranged = sidebar.arrange_projects(base);
    if base.len() > MAX_LAYOUT_PROJECTS || arranged.categories.len() > MAX_PROJECT_CATEGORIES {
        return Err(WorkbenchError::new(
            ErrorCode::LimitExceeded,
            format!(
                "the project layout covers at most {MAX_LAYOUT_PROJECTS} projects and \
                 {MAX_PROJECT_CATEGORIES} categories, and this core has {} projects and {} categories",
                base.len(),
                arranged.categories.len()
            ),
            RetryAdvice::UserActionRequired,
        ));
    }
    Ok(ProjectLayoutView {
        uncategorized: wire(&arranged.uncategorized),
        categories: arranged
            .categories
            .iter()
            .map(|category| ProjectCategoryView {
                id: category.id.clone(),
                name: category.name.clone(),
                projects: wire(&category.projects),
            })
            .collect(),
        revision: revision(&sidebar.project_layout),
        unreadable: arranged
            .unreadable
            .map(|reason| text(&reason, MAX_LAYOUT_REASON_BYTES)),
    })
}

pub(super) fn apply_set(
    document: &mut SidebarDocument,
    command: &SetProjectLayout,
    base: &Base,
) -> Result<Done, WorkspaceRejection> {
    check_expected(
        command.expected_revision,
        revision(&document.sidebar.project_layout),
    )?;
    if base.len() > MAX_LAYOUT_PROJECTS {
        return Err(WorkspaceRejection::Invalid {
            reason: format!("the project layout covers at most {MAX_LAYOUT_PROJECTS} projects"),
        });
    }
    let edit = LayoutEdit {
        uncategorized: command
            .uncategorized
            .iter()
            .map(|id| ProjectId::new(id.as_str()))
            .collect(),
        categories: command
            .categories
            .iter()
            .map(|category| CategoryEdit {
                id: category.id.clone(),
                name: category.name.clone(),
                projects: category
                    .projects
                    .iter()
                    .map(|id| ProjectId::new(id.as_str()))
                    .collect(),
            })
            .collect(),
    };
    let changed = document
        .sidebar
        .set_project_layout(edit, base)
        .map_err(|error| WorkspaceRejection::Invalid {
            reason: error.to_string(),
        })?;
    Ok(Done {
        applied: Applied {
            revision: revision(&document.sidebar.project_layout),
            changed,
            project: None,
        },
        review: None,
        access: false,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{NewThread, ReviewCreation, WorkspaceArea};
    use super::{ProjectId, SidebarDocument, WireProject};
    use workspace_state::{LayoutSlot, SetupThreadBinding, SidebarStore};

    // H-setup-reg: the setup conversation registers its project through the thread
    // path, not through `register_project`; it still goes to the end.
    #[test]
    fn a_setup_project_registered_for_the_first_time_goes_to_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let zulu = dir.path().join("zulu");
        let support = dir.path().join("support");
        std::fs::create_dir_all(&zulu).unwrap();
        std::fs::create_dir_all(&support).unwrap();
        let store = SidebarStore::new(dir.path().join("sidebar.json"));
        let mut document = SidebarDocument::default();
        document
            .sidebar
            .add_project(ProjectId::new("zulu"), "Zulu", &zulu)
            .unwrap();
        store.write(&store.lock().unwrap(), &document).unwrap();
        let area = WorkspaceArea::with_store(
            SidebarStore::new(store.path()),
            None,
            Vec::new(),
            None,
            |_| false,
        );
        let project = WireProject::new(crate::setup::PROJECT).unwrap();
        let thread = workbench_protocol::ids::ThreadId::new("setup-thread").unwrap();
        area.register_setup_thread(
            &NewThread {
                project: &project,
                thread: &thread,
                title_hint: "Setup",
                title_by_model: false,
                project_root: Some(support),
                orchestrator: false,
                fork: None,
                review: ReviewCreation::ProjectDefault,
                begun: false,
                lock_budget: None,
            },
            SetupThreadBinding {
                binding: "binding".into(),
                provider: "provider".into(),
                model: "model".into(),
                submission_id: "submission".into(),
                expected_revision: "revision".into(),
                summary_fingerprint: None,
            },
        )
        .unwrap();

        // "Support" sorts before "Zulu" by name, yet the new project is last.
        let sidebar = store.read_unlocked().unwrap().sidebar;
        let LayoutSlot::Saved(layout) = &sidebar.project_layout else {
            panic!("the first registration saves the order")
        };
        let listed: Vec<_> = layout
            .uncategorized
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(listed, ["zulu", crate::setup::PROJECT]);
    }
}
