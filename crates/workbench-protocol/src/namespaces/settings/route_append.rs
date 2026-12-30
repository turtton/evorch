//! What a `save_provider` did to the routes: the models it newly enabled are appended to the
//! matching routes that a role uses (ADR 0030, #1989).
//!
//! The operation carries only the fixed-size [`RouteAppendSummary`]; the rows are read with
//! `get_route_append_report` while the operation is retained. The words shown for a reason are
//! the client's: the core sends the code and what it is about.
use super::MAX_VALUE_BYTES;
use crate::{
    ids::OperationId,
    limits::MAX_NAME_BYTES,
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};

/// Most added rows, and most skipped rows, one report holds.
pub const MAX_ROUTE_APPEND_ROWS: usize = 64;
/// Most model IDs one skipped row names; the others are only counted.
pub const MAX_ROUTE_APPEND_MODELS: usize = 8;
/// Most bytes of a serialized report.
pub const MAX_ROUTE_APPEND_REPORT_BYTES: usize = 64 * 1024;

/// Why a route a newly enabled model matches was left as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteEditSkipReason {
    /// The route or its role profile is defined in an included file.
    IncludedFile,
    /// Another layer defines the route differently, or the file does not have it.
    NameConflict,
    /// The TOML form of the route does not take a local insertion.
    UneditableForm,
    /// Several enabled models of the provider match the route.
    SeveralModelsMatch,
    /// The route already has the most candidates a route holds.
    CandidateLimit,
    /// The file or the Routing screen would become too large.
    SizeLimit,
    /// A file defining routing or roles changed while the provider was being saved.
    ConfigChanged,
}

/// The counts of a report. Its size does not grow with the configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAppendSummary {
    pub added: u32,
    pub skipped: u32,
    /// The models.dev data is not available, so no route was looked at.
    pub catalog_unavailable: bool,
}

impl RouteAppendSummary {
    /// Whether there is something to tell the person.
    pub const fn is_noteworthy(&self) -> bool {
        self.added > 0 || self.skipped > 0 || self.catalog_unavailable
    }
}

/// The role profile of a row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportScope {
    Default,
    Named(String),
    /// A name that may not be shown.
    Withheld,
}

/// One candidate appended to a route. `None`: a name that may not be shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAppended {
    pub scope: ReportScope,
    pub route: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// One route that was left as it is. `None`: a name that may not be shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAppendSkipped {
    pub scope: ReportScope,
    pub route: Option<String>,
    pub provider: Option<String>,
    pub models: Vec<String>,
    /// Models of this row that are not in `models`.
    pub models_withheld: u32,
    pub reason: RouteEditSkipReason,
    /// The included file, for [`RouteEditSkipReason::IncludedFile`].
    pub file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAppendReport {
    pub operation_id: OperationId,
    /// When the models.dev data used was fetched, in Unix seconds.
    pub catalog_fetched_at: Option<u64>,
    pub added: Vec<RouteAppended>,
    pub skipped: Vec<RouteAppendSkipped>,
    pub omitted_added: u32,
    pub omitted_skipped: u32,
}

fn check_name(field: &'static str, name: Option<&String>) -> Result<(), ValidationError> {
    name.map_or(Ok(()), |name| {
        check_line(field, name, MAX_NAME_BYTES, false)
    })
}

impl ReportScope {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Named(name) => check_line("scope", name, MAX_NAME_BYTES, false),
            Self::Default | Self::Withheld => Ok(()),
        }
    }
}

impl RouteAppendReport {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("added", self.added.len(), MAX_ROUTE_APPEND_ROWS)?;
        check_count("skipped", self.skipped.len(), MAX_ROUTE_APPEND_ROWS)?;
        for row in &self.added {
            row.scope.validate()?;
            check_name("added.route", row.route.as_ref())?;
            check_name("added.provider", row.provider.as_ref())?;
            check_name("added.model", row.model.as_ref())?;
        }
        for row in &self.skipped {
            row.scope.validate()?;
            check_name("skipped.route", row.route.as_ref())?;
            check_name("skipped.provider", row.provider.as_ref())?;
            check_count("skipped.models", row.models.len(), MAX_ROUTE_APPEND_MODELS)?;
            for model in &row.models {
                check_line("skipped.model", model, MAX_NAME_BYTES, false)?;
            }
            if let Some(file) = &row.file {
                check_line("skipped.file", file, MAX_VALUE_BYTES, false)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
