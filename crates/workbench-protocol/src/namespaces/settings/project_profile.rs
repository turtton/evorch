//! The role configuration a project selects: the command that writes the selection into the
//! project's own file and the query for the view of it that the project dialog shows.
//!
//! * The selection is the `role_profile` key of `<project>/.agents/evorch/config.toml` and
//!   nothing else holds it. `profile: None` removes the key, so the project follows the user
//!   configuration again; it never writes `default`.
//! * Defining a role configuration (Routing, Agent roles, role profiles) and choosing it for a
//!   project are separate operations: this command changes no definition.
//! * The command quotes the revision of the project file the view was read at, answers as a
//!   settings operation like every save, and applies only to runs the project starts after
//!   it ends. It is not `reload_models` and never touches a run that is working.
use super::{MAX_ROLE_PROFILES, SettingsRevision};
use crate::{
    ids::{OperationId, ProjectId},
    limits::MAX_NAME_BYTES,
    validation::{ValidationError, check_count, check_line, check_text},
};
use serde::{Deserialize, Serialize};

/// Longest explanation a [`ProjectRoleProfileView`] carries.
pub const MAX_PROFILE_PROBLEM_BYTES: usize = 512;

/// Select `profile` (`None`: follow the user configuration) for `project`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetProjectRoleProfile {
    pub operation_id: OperationId,
    pub project: ProjectId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// [`ProjectRoleProfileView::revision`], the hash of the project file this was decided on.
    pub expected_project_config_revision: SettingsRevision,
}

impl SetProjectRoleProfile {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        self.profile.as_deref().map_or(Ok(()), |name| {
            check_line("profile", name, MAX_NAME_BYTES, false)
        })
    }
}

/// What a project's role configuration is, as the project dialog shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRoleProfileView {
    /// The name the project's own file selects; `None` follows the user configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    /// The configuration the project's runs get: a defined name, or `default` (the top-level
    /// `[agents]` / `[routing]`).
    pub effective: String,
    /// Why `selected` is not what `effective` says (a name nobody defines), kept in the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// The named configurations the project may select, by name. Definitions that come from
    /// files the user configuration includes are listed too and are edited there, not here.
    pub candidates: Vec<String>,
    /// The hash of the bytes of the project's file (an absent file hashes as an empty one).
    pub revision: SettingsRevision,
}

/// The answer to `get_project_role_profile`: the view of `project`, or none when its file cannot
/// be shown (not readable, not a regular file, too large, not text, or a directory on the way
/// that leads outside the project).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRoleProfileReply {
    pub project: ProjectId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<ProjectRoleProfileView>,
}

impl ProjectRoleProfileReply {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.view
            .as_ref()
            .map_or(Ok(()), ProjectRoleProfileView::validate)
    }
}

impl ProjectRoleProfileView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if let Some(selected) = &self.selected {
            check_line("selected", selected, MAX_NAME_BYTES, false)?;
        }
        check_line("effective", &self.effective, MAX_NAME_BYTES, false)?;
        if let Some(problem) = &self.problem {
            check_text("problem", problem, MAX_PROFILE_PROBLEM_BYTES, false)?;
        }
        check_count("candidates", self.candidates.len(), MAX_ROLE_PROFILES)?;
        self.candidates
            .iter()
            .try_for_each(|name| check_line("candidate", name, MAX_NAME_BYTES, false))
    }
}
