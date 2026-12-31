//! Routes proposed from the models.dev grouping (ADR 0030, #1989): the client asks for a preview,
//! the person selects some of the proposals, and only the selected routes are added.
//!
//! The core keeps what it showed while the preparing operation is retained; an add names the
//! routes, never their contents.
use super::{MAX_ROUTE_CANDIDATES, MAX_ROUTES, RouteCandidate, SettingsRevision};
use crate::{
    ids::OperationId,
    limits::MAX_NAME_BYTES,
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};

/// Most bytes of a serialized preview.
pub const MAX_GENERATED_ROUTE_PREVIEW_BYTES: usize = 128 * 1024;

/// Propose routes for the role profile `profile` (`None`: `default`) of the file at
/// `expected_revision`. Writes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareGeneratedRoutes {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

/// Add the routes `names` of the preview `prepare_id`, exactly as it showed them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddGeneratedRoutes {
    pub operation_id: OperationId,
    pub prepare_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedRoute {
    pub name: String,
    /// In the order they are tried.
    pub candidates: Vec<RouteCandidate>,
}

/// Groups that are not proposed, by why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedRouteCounts {
    /// A route of the role profile already pools the same model.
    pub already_grouped: u32,
    /// The name is used, or two groups would take it.
    pub name_conflict: u32,
    /// One provider has several enabled models of the same identity.
    pub several_models_match: u32,
    /// A name that may not be shown.
    pub undisplayable: u32,
    /// Beyond the candidates of a route or the size of this preview.
    pub over_limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedRoutePreview {
    pub prepare_id: OperationId,
    pub revision: SettingsRevision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// When the models.dev data used was fetched, in Unix seconds.
    pub catalog_fetched_at: Option<u64>,
    pub proposals: Vec<GeneratedRoute>,
    pub not_proposed: GeneratedRouteCounts,
}

impl PrepareGeneratedRoutes {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        self.profile.as_ref().map_or(Ok(()), |profile| {
            check_line("profile", profile, MAX_NAME_BYTES, false)
        })
    }
}

impl AddGeneratedRoutes {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        if self.names.is_empty() {
            return Err(ValidationError::Empty { field: "names" });
        }
        check_count("names", self.names.len(), MAX_ROUTES)?;
        self.names
            .iter()
            .try_for_each(|name| check_line("names", name, MAX_NAME_BYTES, false))
    }
}

impl GeneratedRoutePreview {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if let Some(profile) = &self.profile {
            check_line("profile", profile, MAX_NAME_BYTES, false)?;
        }
        check_count("proposals", self.proposals.len(), MAX_ROUTES)?;
        for proposal in &self.proposals {
            check_line("proposal.name", &proposal.name, MAX_NAME_BYTES, false)?;
            check_count(
                "proposal.candidates",
                proposal.candidates.len(),
                MAX_ROUTE_CANDIDATES,
            )?;
            proposal
                .candidates
                .iter()
                .try_for_each(RouteCandidate::validate)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
