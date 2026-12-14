use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::layout::LayoutSlot;
use crate::project::{canonical_directory, validate_stored_allowed_directory};
use crate::{
    ProjectError, ProjectId, ProjectRecord, SidebarError, ThreadError, ThreadId, ThreadRecord,
    TrustState,
};

pub const SIDEBAR_SCHEMA_VERSION: u32 = crate::family::FAMILY_SCHEMA_VERSION;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarState {
    pub version: u32,
    pub projects: Vec<ProjectRecord>,
    pub selected_project: Option<ProjectId>,
    pub threads: Vec<ThreadRecord>,
    pub active_thread: Option<ThreadId>,
    /// The archive and pin state of each conversation family; see [`crate::family`].
    #[serde(default)]
    pub families: Vec<crate::family::FamilyState>,
    /// Threads two sidebars gave different parents (a thread's parent never changes, so
    /// this is a conflict in the input, not an edit). They and their descendants have no
    /// resolvable family until the file is repaired by hand.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_conflicts: Vec<ThreadId>,
    /// The order and categories of the projects; see [`crate::layout`].
    #[serde(
        default,
        skip_serializing_if = "LayoutSlot::is_absent",
        deserialize_with = "LayoutSlot::deserialize_field"
    )]
    pub project_layout: LayoutSlot,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            version: SIDEBAR_SCHEMA_VERSION,
            projects: Vec::new(),
            selected_project: None,
            threads: Vec::new(),
            active_thread: None,
            families: Vec::new(),
            parent_conflicts: Vec::new(),
            project_layout: LayoutSlot::Absent,
        }
    }
}

impl SidebarState {
    pub fn add_project(
        &mut self,
        id: ProjectId,
        name: impl Into<String>,
        repo_root: &Path,
    ) -> Result<(), ProjectError> {
        let repo_root = canonical_directory(repo_root)?;
        if self
            .projects
            .iter()
            .any(|project| project.repo_root == repo_root)
        {
            return Err(ProjectError::DuplicateProject);
        }
        self.projects.push(ProjectRecord {
            id,
            name: name.into(),
            repo_root,
            allowed_directories: Vec::new(),
            trust: TrustState::Unapproved,
            next_thread_sandbox_review: None,
        });
        Ok(())
    }

    pub fn set_project_trust(
        &mut self,
        id: &ProjectId,
        trust: TrustState,
    ) -> Result<(), ProjectError> {
        self.projects
            .iter_mut()
            .find(|project| &project.id == id)
            .ok_or(ProjectError::UnknownProject)?
            .trust = trust;
        Ok(())
    }

    /// Renames the display name only; the id keeps threads bound.
    pub fn rename_project(&mut self, id: &ProjectId, name: &str) -> Result<(), ProjectError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(ProjectError::EmptyName);
        }
        self.projects
            .iter_mut()
            .find(|project| &project.id == id)
            .ok_or(ProjectError::UnknownProject)?
            .name = name.to_owned();
        Ok(())
    }

    pub fn select_project(&mut self, id: &ProjectId) -> Result<(), ProjectError> {
        if !self.projects.iter().any(|project| &project.id == id) {
            return Err(ProjectError::UnknownProject);
        }
        self.selected_project = Some(id.clone());
        Ok(())
    }

    pub fn add_allowed_directory(
        &mut self,
        project_id: &ProjectId,
        path: &Path,
        trust: TrustState,
    ) -> Result<(), ProjectError> {
        self.projects
            .iter_mut()
            .find(|project| &project.id == project_id)
            .ok_or(ProjectError::UnknownProject)?
            .add_allowed_directory(path, trust)
    }

    pub fn set_allowed_trust(
        &mut self,
        project_id: &ProjectId,
        path: &Path,
        trust: TrustState,
    ) -> Result<(), ProjectError> {
        self.projects
            .iter_mut()
            .find(|project| &project.id == project_id)
            .ok_or(ProjectError::UnknownProject)?
            .set_allowed_trust(path, trust)
    }

    pub fn remove_allowed_directory(
        &mut self,
        project_id: &ProjectId,
        path: &Path,
    ) -> Result<(), ProjectError> {
        self.projects
            .iter_mut()
            .find(|project| &project.id == project_id)
            .ok_or(ProjectError::UnknownProject)?
            .remove_allowed_directory(path)
    }

    /// The placeholder title given to a thread created without a user-chosen title.
    /// Single source for every creation path; `ThreadRecord::title_is_placeholder`
    /// marks the thread so the title is never recognised by its text.
    pub fn next_placeholder_title(&self) -> String {
        format!("thread-{}", self.threads.len() + 1)
    }

    pub fn create_thread(
        &mut self,
        id: ThreadId,
        project_id: ProjectId,
        title: impl Into<String>,
    ) -> Result<(), ThreadError> {
        if !self.projects.iter().any(|project| project.id == project_id) {
            return Err(ThreadError::UnknownProject);
        }
        if self.threads.iter().any(|thread| thread.id == id) {
            return Err(ThreadError::DuplicateThread);
        }
        self.threads.push(ThreadRecord::new(id, project_id, title));
        Ok(())
    }

    /// Activating a thread also selects the project it belongs to.
    pub fn switch_thread(&mut self, id: &ThreadId) -> Result<(), ThreadError> {
        let project = self
            .threads
            .iter()
            .find(|thread| &thread.id == id)
            .ok_or(ThreadError::UnknownThread)?
            .project_id
            .clone();
        self.selected_project = Some(project);
        self.active_thread = Some(id.clone());
        Ok(())
    }

    /// Applies the ledger's projection of a lane to its thread, unless the thread already
    /// holds a newer management revision (a late event or an old scan must not undo a
    /// later change). The lane's management alone decides where it hangs, so the
    /// thread's `parent_thread_id` is cleared: it is never a management relation. Returns
    /// whether the record changed.
    ///
    /// # Errors
    /// `id` is unknown, or the thread already is another lane.
    pub fn apply_lane_link(
        &mut self,
        id: &ThreadId,
        link: crate::LaneLink,
    ) -> Result<bool, ThreadError> {
        let changed = self.set_lane_link(id, link)?;
        if changed {
            self.refresh_derived();
        }
        Ok(changed)
    }

    /// [`Self::apply_lane_link`] without recomputing the derived archive and pin fields,
    /// for a caller applying many links that calls [`Self::refresh_derived`] once after.
    ///
    /// # Errors
    /// As [`Self::apply_lane_link`].
    pub fn set_lane_link(
        &mut self,
        id: &ThreadId,
        link: crate::LaneLink,
    ) -> Result<bool, ThreadError> {
        let thread = self.thread_mut(id)?;
        if let Some(current) = &thread.lane {
            if current.lane_id != link.lane_id {
                return Err(ThreadError::LaneConflict);
            }
            if !link.supersedes(current) {
                return Ok(false);
            }
        }
        let changed = thread.lane.as_ref() != Some(&link) || thread.parent_thread_id.is_some();
        thread.lane = Some(link);
        thread.parent_thread_id = None;
        Ok(changed)
    }

    /// Pins or unpins the whole family of `id`.
    pub fn set_pinned(&mut self, id: &ThreadId, pinned: bool) -> Result<(), ThreadError> {
        self.set_family_pinned(id, pinned).map(|_| ())
    }

    pub fn set_thread_extra_read_dirs(
        &mut self,
        id: &ThreadId,
        dirs: &[PathBuf],
    ) -> Result<(), ThreadError> {
        let thread = self
            .threads
            .iter()
            .find(|thread| &thread.id == id)
            .ok_or(ThreadError::UnknownThread)?;
        let root = &self
            .projects
            .iter()
            .find(|project| project.id == thread.project_id)
            .ok_or(ThreadError::UnknownProject)?
            .repo_root;
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());

        let mut normalized = Vec::new();
        let mut unique = BTreeSet::new();
        for path in dirs {
            let canonical = canonical_directory(path).map_err(|error| {
                ThreadError::InvalidReadDirectory(format!("'{}': {error}", path.display()))
            })?;
            if crate::project::is_too_broad(&canonical) {
                return Err(ThreadError::InvalidReadDirectory(format!(
                    "'{}' is too broad",
                    path.display()
                )));
            }
            if canonical.starts_with(&root) || root.starts_with(&canonical) {
                return Err(ThreadError::InvalidReadDirectory(format!(
                    "'{}' overlaps the project root",
                    path.display()
                )));
            }
            if unique.insert(canonical.clone()) {
                normalized.push(canonical);
            }
        }
        self.thread_mut(id)?.extra_read_dirs = normalized;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), SidebarError> {
        if self.version != SIDEBAR_SCHEMA_VERSION {
            return Err(SidebarError::Validation(format!(
                "unsupported sidebar version {}; supported version is {SIDEBAR_SCHEMA_VERSION}",
                self.version
            )));
        }
        let mut projects = BTreeSet::new();
        for project in &self.projects {
            if !projects.insert(&project.id) {
                return Err(SidebarError::Validation(format!(
                    "duplicate project '{}'",
                    project.id
                )));
            }
            if !project.repo_root.is_absolute() || !project.repo_root.is_dir() {
                return Err(SidebarError::Validation(format!(
                    "invalid project root '{}'",
                    project.repo_root.display()
                )));
            }
            let mut validated_project = project.clone();
            validated_project.allowed_directories.clear();
            let mut allowed_directories = project.allowed_directories.iter().collect::<Vec<_>>();
            allowed_directories.sort_by_key(|directory| directory.path.components().count());
            for directory in allowed_directories {
                validate_stored_allowed_directory(&validated_project, directory)?;
                validated_project
                    .allowed_directories
                    .push(directory.clone());
            }
        }
        let mut family_keys = BTreeSet::new();
        for family in &self.families {
            if !family_keys.insert(&family.key) {
                return Err(SidebarError::Validation(format!(
                    "duplicate family state '{}'",
                    family.key
                )));
            }
        }
        if self
            .selected_project
            .as_ref()
            .is_some_and(|id| !projects.contains(id))
        {
            return Err(SidebarError::Validation(
                "selected project does not exist".to_owned(),
            ));
        }
        let mut threads = BTreeSet::new();
        for thread in &self.threads {
            if !threads.insert(&thread.id) {
                return Err(SidebarError::Validation(format!(
                    "duplicate thread '{}'",
                    thread.id
                )));
            }
            if !projects.contains(&thread.project_id) {
                return Err(SidebarError::Validation(format!(
                    "thread '{}' references unknown project",
                    thread.id
                )));
            }
            if let Some(path) = thread
                .extra_read_dirs
                .iter()
                .find(|path| !path.is_absolute())
            {
                return Err(SidebarError::Validation(format!(
                    "thread '{}' has relative extra read directory '{}'",
                    thread.id,
                    path.display()
                )));
            }
        }
        if self
            .active_thread
            .as_ref()
            .is_some_and(|id| !threads.contains(id))
        {
            return Err(SidebarError::Validation(
                "active thread does not exist".to_owned(),
            ));
        }
        Ok(())
    }

    fn thread_mut(&mut self, id: &ThreadId) -> Result<&mut ThreadRecord, ThreadError> {
        self.threads
            .iter_mut()
            .find(|thread| &thread.id == id)
            .ok_or(ThreadError::UnknownThread)
    }
}
