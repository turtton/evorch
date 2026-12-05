//! The usage analysis: where the usage of a period went, by provider, model, project,
//! thread, agent role and purpose, and how the cost of the main models moved day by day.
//!
//! One question reads the ledger once, under the period and the [`UsageFilter`] of the
//! usage summary, and answers every dimension from that one moment: each dimension
//! (`providers`, `models`, `projects`, `threads`, `roles`, `purposes`) adds up to `totals`,
//! and `totals` is what the summary of the same question counts. A dimension lists at most
//! [`MAX_ANALYSIS_GROUPS`] groups; the rest are folded into its `omitted_totals`, never
//! dropped, so the client can still draw a part-to-whole picture that sums to the whole.
//!
//! The core does not know which cost the reader looks at (the recorded one or the one at
//! current prices), so the groups it lists are the ones that rank among the first by either:
//! the client ranks them again by the cost it shows.
use super::{UsageDay, UsageFilter, UsageModel, UsageModelRef, UsageRange, UsageTotals};
use crate::{
    ids::OperationId,
    limits::MAX_NAME_BYTES,
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};

/// Most groups one dimension lists (the rest are folded into its `omitted_totals`).
pub const MAX_ANALYSIS_GROUPS: usize = 64;
/// Most models whose daily cost an analysis lists.
pub const MAX_ANALYSIS_SERIES: usize = 12;
/// Most days of each model's daily cost: the newest ones. A full period of 400 days for every
/// series would not fit one wire frame, so the series cover a shorter window (`model_days_from`).
pub const MAX_ANALYSIS_SERIES_DAYS: usize = 120;
/// Most projects (rows) and models (columns) of the Project x Model cells, each without
/// the fold-in of the rest.
pub const MAX_ANALYSIS_MATRIX_ROWS: usize = 24;
pub const MAX_ANALYSIS_MATRIX_COLUMNS: usize = 16;

/// The analysis of a period. It is its own read operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetUsageAnalysis {
    pub operation_id: OperationId,
    pub range: UsageRange,
    #[serde(default, skip_serializing_if = "UsageFilter::is_empty")]
    pub filter: UsageFilter,
}

/// What a group of a dimension is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageGroupKey {
    /// A provider, project id, thread id, role, purpose, as the ledger holds it.
    Value(String),
    /// The ledger does not know it: a request recorded without a project, role or purpose,
    /// or a run no thread owns. Not a value that was rolled up.
    Unknown,
    /// Requests of days the roll-up already folded: a rolled-up day keeps no thread, so
    /// these cannot be told apart by thread. Only the thread dimension has this group.
    RolledUp,
}

/// What one group of a dimension used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageGroup {
    pub key: UsageGroupKey,
    pub totals: UsageTotals,
}

/// One dimension: the listed groups, and what the others used together.
///
/// `Unknown` and `RolledUp` are always listed when they hold anything. The groups, the
/// groups left out and the totals of the question add up exactly.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageGroups {
    pub groups: Vec<UsageGroup>,
    /// How many groups are folded into `omitted_totals`.
    pub omitted: u32,
    pub omitted_totals: UsageTotals,
}

/// The models, in the same shape as [`UsageGroups`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageModelGroups {
    pub models: Vec<UsageModel>,
    pub omitted: u32,
    pub omitted_totals: UsageTotals,
}

/// The days one model was used on (a day without a request is not listed), oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageModelDays {
    pub model: UsageModelRef,
    pub days: Vec<UsageDay>,
}

/// What each project used of each model.
///
/// `projects` are the rows and `models` the columns; a row has one cell per column and, last,
/// one for the models that are not columns. `other_projects` is that row for the projects that
/// are not rows. The row of an unknown project is listed like any other. Every cell of every
/// row, with `other_projects`, adds up to the totals of the question.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageMatrix {
    pub projects: Vec<UsageGroupKey>,
    pub models: Vec<UsageModelRef>,
    /// Row-major: `projects.len()` rows of `models.len() + 1` cells.
    pub cells: Vec<UsageTotals>,
    /// `models.len() + 1` cells, or none when every project is a row.
    pub other_projects: Vec<UsageTotals>,
    /// How many projects are folded into `other_projects`.
    pub projects_omitted: u32,
    /// How many models are folded into the last cell of each row.
    pub models_omitted: u32,
}

impl UsageMatrix {
    /// The cells of a row of the matrix, including the last one for the other models.
    pub fn width(&self) -> usize {
        self.models.len() + 1
    }
}

/// The usage of a period, by dimension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageAnalysis {
    pub range: UsageRange,
    /// First and last day the analysis covers (`YYYY-MM-DD`).
    pub from_day: String,
    pub to_day: String,
    /// What the summary of the same question counts.
    pub totals: UsageTotals,
    /// Oldest first; at most [`super::MAX_USAGE_DAYS`] (the newest).
    pub days: Vec<UsageDay>,
    pub days_omitted: u32,
    pub providers: UsageGroups,
    pub models: UsageModelGroups,
    pub projects: UsageGroups,
    /// Retained requests by the thread that owns their run; the requests of rolled-up days
    /// are the `RolledUp` group.
    pub threads: UsageGroups,
    pub roles: UsageGroups,
    pub purposes: UsageGroups,
    /// The daily cost of the models that rank first by either cost, at most
    /// [`MAX_ANALYSIS_SERIES`], over the newest at most [`MAX_ANALYSIS_SERIES_DAYS`] days that
    /// the `days` above list (only the days a model was used on).
    pub model_days: Vec<UsageModelDays>,
    /// The first day the series cover: the oldest of those days. Older days are in `days` only,
    /// so a client says that the series start here instead of drawing them as zero.
    pub model_days_from: String,
    pub matrix: UsageMatrix,
    /// As in the summary: what a thread filter leaves out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rolled_up_requests_excluded: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub older_requests_excluded: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl UsageGroups {
    fn validate(&self, field: &'static str) -> Result<(), ValidationError> {
        check_count(field, self.groups.len(), MAX_ANALYSIS_GROUPS)?;
        for group in &self.groups {
            if let UsageGroupKey::Value(value) = &group.key {
                check_line(field, value, MAX_NAME_BYTES, true)?;
            }
        }
        Ok(())
    }
}

impl UsageAnalysis {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("from_day", &self.from_day, 16, false)?;
        check_line("to_day", &self.to_day, 16, false)?;
        check_count("days", self.days.len(), super::MAX_USAGE_DAYS)?;
        for day in &self.days {
            check_line("day", &day.day, 16, false)?;
        }
        self.providers.validate("providers")?;
        self.projects.validate("projects")?;
        self.threads.validate("threads")?;
        self.roles.validate("roles")?;
        self.purposes.validate("purposes")?;
        check_count("models", self.models.models.len(), MAX_ANALYSIS_GROUPS)?;
        for model in &self.models.models {
            check_line("provider", &model.provider, MAX_NAME_BYTES, true)?;
            check_line("model", &model.model, MAX_NAME_BYTES, true)?;
        }
        check_count("model_days", self.model_days.len(), MAX_ANALYSIS_SERIES)?;
        check_line("model_days_from", &self.model_days_from, 16, true)?;
        for series in &self.model_days {
            check_line("provider", &series.model.provider, MAX_NAME_BYTES, true)?;
            check_line("model", &series.model.model, MAX_NAME_BYTES, true)?;
            check_count("model days", series.days.len(), MAX_ANALYSIS_SERIES_DAYS)?;
            for day in &series.days {
                check_line("day", &day.day, 16, false)?;
            }
        }
        self.matrix.validate()
    }
}

impl UsageMatrix {
    fn validate(&self) -> Result<(), ValidationError> {
        check_count(
            "matrix projects",
            self.projects.len(),
            MAX_ANALYSIS_MATRIX_ROWS,
        )?;
        check_count(
            "matrix models",
            self.models.len(),
            MAX_ANALYSIS_MATRIX_COLUMNS,
        )?;
        for project in &self.projects {
            if let UsageGroupKey::Value(value) = project {
                check_line("project", value, MAX_NAME_BYTES, true)?;
            }
        }
        for model in &self.models {
            check_line("provider", &model.provider, MAX_NAME_BYTES, true)?;
            check_line("model", &model.model, MAX_NAME_BYTES, true)?;
        }
        let width = self.width();
        if self.cells.len() != self.projects.len() * width {
            return Err(ValidationError::Inconsistent {
                field: "cells",
                reason: "must hold one cell per model column, and one more, for each project",
            });
        }
        if !self.other_projects.is_empty() && self.other_projects.len() != width {
            return Err(ValidationError::Inconsistent {
                field: "other_projects",
                reason: "must be empty or as wide as a row",
            });
        }
        Ok(())
    }
}
