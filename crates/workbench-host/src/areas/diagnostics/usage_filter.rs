//! The one predicate of the usage reads: the summary and the live usage count a ledger
//! row only if [`Resolved::request`] (or [`Resolved::daily`] for a rolled-up day) says so,
//! so a figure means the same wherever it is shown.
//!
//! A project, a provider, a model, a role and a purpose are columns of a request and of a
//! rolled-up day alike; the project of a retained request is that of the thread its run belongs
//! to (the storage resolves it from the run ownership), the project of a day is the one the
//! roll-up kept. A thread is not a column: a rolled-up day keeps no run, so a thread is
//! resolved the way the scoped usage of a thread resolves it (its runs, whichever of them
//! the ledger's late attribution has bound) and applies to the retained requests only.
use std::collections::BTreeSet;

use super::{day_label, day_number};
use crate::queries::storage_error;
use storage::{
    Database,
    usage::{UsageDailyRow, UsageRequestPageQuery, UsageRequestRow},
};
use workbench_protocol::{
    errors::WorkbenchError,
    ids::ProjectId,
    limits::MAX_NAME_BYTES,
    namespaces::diagnostics::{
        MAX_USAGE_FACETS, THREAD_USAGE_DAYS, UsageFacets, UsageFilter, UsageModelRef,
    },
    validation::check_line,
};

/// A [`UsageFilter`] with its thread turned into the runs it consists of.
pub(super) struct Resolved {
    filter: UsageFilter,
    /// The runs of the chosen thread; `None` when no thread is chosen.
    runs: Option<BTreeSet<String>>,
    /// The first local day a thread's retained requests count: [`THREAD_USAGE_DAYS`] days back,
    /// today included. Only a thread filter has one; every other question keeps the detail it
    /// finds however old it is.
    thread_floor: Option<String>,
}

impl Resolved {
    /// Counts everything.
    #[cfg(test)]
    pub(super) fn all() -> Self {
        Self {
            filter: UsageFilter::default(),
            runs: None,
            thread_floor: None,
        }
    }

    /// # Errors
    /// The database cannot be read.
    pub(super) fn new(
        database: &Database,
        filter: &UsageFilter,
        today: &str,
    ) -> Result<Self, WorkbenchError> {
        let runs = match &filter.thread {
            Some(thread) => Some(
                database
                    .runs_of_thread(thread.as_str())
                    .map_err(storage_error)?
                    .into_iter()
                    .map(|run| run.run_id)
                    .collect(),
            ),
            None => None,
        };
        let thread_floor = runs.as_ref().and_then(|_| {
            let back = i64::from(THREAD_USAGE_DAYS) - 1;
            Some(day_label(day_number(today)? - back))
        });
        Ok(Self {
            filter: filter.clone(),
            runs,
            thread_floor,
        })
    }

    /// The runs of the chosen thread; `None` when no thread is chosen.
    pub(super) fn thread_runs(&self) -> Option<Vec<String>> {
        self.runs
            .as_ref()
            .map(|runs| runs.iter().cloned().collect())
    }

    /// The first day a retained request counts, given the first day of the period: a thread's
    /// requests are counted from [`THREAD_USAGE_DAYS`] days back at the earliest.
    pub(super) fn first_day<'a>(&'a self, from: &'a str) -> &'a str {
        match &self.thread_floor {
            Some(floor) if floor.as_str() > from => floor,
            _ => from,
        }
    }

    /// Sets on a page query the conditions that are columns of a request: the project, the
    /// provider, the model, the role and the purpose (the same as [`Self::request`] tests).
    pub(super) fn narrow<'a>(&'a self, query: &mut UsageRequestPageQuery<'a>) {
        let filter = &self.filter;
        query.project_id = filter.project.as_ref().map(ProjectId::as_str);
        query.provider = filter.provider.as_deref();
        query.model = filter.model.as_deref();
        query.role = filter.role.as_deref();
        query.purpose = filter.purpose.as_deref();
    }

    fn is_all(&self) -> bool {
        self.runs.is_none() && self.filter.is_empty()
    }

    /// Whether a retained request is counted.
    pub(super) fn request(&self, row: &UsageRequestRow) -> bool {
        if self.is_all() {
            return true;
        }
        self.request_apart_from_floor(row)
            && self
                .thread_floor
                .as_ref()
                .is_none_or(|floor| row.day.as_str() >= floor.as_str())
    }

    /// Whether only the age keeps a retained request out: it matches every condition of the
    /// question but lies before the window a thread's requests are counted in.
    pub(super) fn left_out_by_age(&self, row: &UsageRequestRow) -> bool {
        self.thread_floor
            .as_ref()
            .is_some_and(|floor| row.day.as_str() < floor.as_str())
            && self.request_apart_from_floor(row)
    }

    fn request_apart_from_floor(&self, row: &UsageRequestRow) -> bool {
        let record = &row.record;
        let filter = &self.filter;
        filter
            .project
            .as_ref()
            .is_none_or(|project| row.project_id.as_deref() == Some(project.as_str()))
            && filter
                .provider
                .as_ref()
                .is_none_or(|p| *p == record.provider)
            && filter.model.as_ref().is_none_or(|m| *m == record.model)
            && matches_optional(filter.role.as_ref(), record.role.as_deref())
            && matches_optional(filter.purpose.as_ref(), record.purpose.as_deref())
            && self.runs.as_ref().is_none_or(|runs| {
                record
                    .run_id
                    .as_deref()
                    .is_some_and(|run| runs.contains(run))
            })
    }

    /// Whether a rolled-up day is counted: never while a thread is chosen.
    pub(super) fn daily(&self, row: &UsageDailyRow) -> bool {
        self.runs.is_none() && self.daily_apart_from_thread(row)
    }

    /// Whether only the thread keeps a rolled-up day out: the day matches every other
    /// condition. These are the requests a thread filter cannot attribute.
    pub(super) fn daily_left_out_by_thread(&self, row: &UsageDailyRow) -> bool {
        self.runs.is_some() && self.daily_apart_from_thread(row)
    }

    fn daily_apart_from_thread(&self, row: &UsageDailyRow) -> bool {
        let filter = &self.filter;
        filter
            .project
            .as_ref()
            .is_none_or(|project| row.project_id.as_deref() == Some(project.as_str()))
            && filter.provider.as_ref().is_none_or(|p| *p == row.provider)
            && filter.model.as_ref().is_none_or(|m| *m == row.model)
            && matches_optional(filter.role.as_ref(), row.role.as_deref())
            && matches_optional(filter.purpose.as_ref(), row.purpose.as_deref())
    }
}

fn matches_optional(wanted: Option<&String>, value: Option<&str>) -> bool {
    wanted.is_none_or(|wanted| value == Some(wanted.as_str()))
}

/// The values the rows of a period hold, collected from every row whatever the filter is
/// (borrowing them: one pass, nothing copied per row).
#[derive(Default)]
pub(super) struct FacetSets<'a> {
    models: BTreeSet<(&'a str, &'a str)>,
    roles: BTreeSet<&'a str>,
    purposes: BTreeSet<&'a str>,
    projects: BTreeSet<&'a str>,
}

impl<'a> FacetSets<'a> {
    pub(super) fn request(&mut self, row: &'a UsageRequestRow) {
        let record = &row.record;
        self.add(
            &record.provider,
            &record.model,
            record.role.as_deref(),
            record.purpose.as_deref(),
            row.project_id.as_deref(),
        );
    }

    pub(super) fn daily(&mut self, row: &'a UsageDailyRow) {
        self.add(
            &row.provider,
            &row.model,
            row.role.as_deref(),
            row.purpose.as_deref(),
            row.project_id.as_deref(),
        );
    }

    fn add(
        &mut self,
        provider: &'a str,
        model: &'a str,
        role: Option<&'a str>,
        purpose: Option<&'a str>,
        project: Option<&'a str>,
    ) {
        self.models.insert((provider, model));
        self.roles.extend(role);
        self.purposes.extend(purpose);
        self.projects.extend(project);
    }

    /// The facets of the wire: only values a filter could name, at most
    /// [`MAX_USAGE_FACETS`] of each kind (the first in order).
    pub(super) fn finish(self) -> UsageFacets {
        let name = |value: &&str| check_line("facet", value, MAX_NAME_BYTES, false).is_ok();
        let names = |values: BTreeSet<&str>| -> Vec<String> {
            values
                .into_iter()
                .filter(name)
                .take(MAX_USAGE_FACETS)
                .map(str::to_owned)
                .collect()
        };
        UsageFacets {
            models: self
                .models
                .into_iter()
                .filter(|(provider, model)| name(provider) && name(model))
                .take(MAX_USAGE_FACETS)
                .map(|(provider, model)| UsageModelRef {
                    provider: provider.to_owned(),
                    model: model.to_owned(),
                })
                .collect(),
            roles: names(self.roles),
            purposes: names(self.purposes),
            projects: self
                .projects
                .into_iter()
                .filter_map(|project| ProjectId::new(project).ok())
                .take(MAX_USAGE_FACETS)
                .collect(),
        }
    }
}
