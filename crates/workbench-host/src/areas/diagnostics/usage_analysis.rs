//! The usage analysis: the rows of the period read once and reduced to every dimension at
//! the same time, under the one predicate of the usage reads ([`Resolved`]).
//!
//! Each row is priced once and its totals are added to the group it falls in of every
//! dimension. Nothing is copied per dimension: the maps are keyed by what the rows already
//! hold (`&str`), so a dimension costs one more lookup per row, not one more pass or one more
//! copy of the rows. Every dimension therefore adds up to the same totals the summary counts.
//!
//! Which cost the reader ranks by (recorded, or at the current prices) is not known here, so a
//! dimension lists the groups that rank first by either, plus `Unknown` and `RolledUp`
//! whenever they hold anything, and folds all others into one `omitted_totals`.
use super::{
    CurrentPricer, add_daily, add_request, consistent_rows, day_label, day_number, earlier,
    first_day, first_line, merge, usage_filter::Resolved,
};
use crate::queries::storage_error;
use latency::{Latency, ttft_of};
use recorder::pricing::UsagePricing;
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use storage::{
    Database,
    usage::{UsageDailyRow, UsageRequestRow},
};
use workbench_protocol::{
    errors::WorkbenchError,
    namespaces::diagnostics::{
        MAX_ANALYSIS_MATRIX_COLUMNS, MAX_ANALYSIS_MATRIX_ROWS, MAX_ANALYSIS_SERIES_DAYS,
        MAX_USAGE_DAYS, THREAD_USAGE_DAYS, TtftQuantiles, UsageAnalysis, UsageDay, UsageFilter,
        UsageGroup, UsageGroupKey, UsageGroups, UsageMatrix, UsageModel, UsageModelDays,
        UsageModelGroups, UsageModelRef, UsageRange, UsageTotals,
    },
};

mod latency;

/// Groups of a dimension that rank first by each cost; at most twice this many are listed,
/// which stays inside the wire's bound (`MAX_ANALYSIS_GROUPS`).
const RANKED_PER_COST: usize = 24;
/// Models whose daily cost is listed, by each cost.
const SERIES_PER_COST: usize = 5;
/// Projects and models of the matrix, by each cost.
const MATRIX_ROWS_PER_COST: usize = 8;
const MATRIX_COLUMNS_PER_COST: usize = 6;

/// What a group is keyed by, borrowing it from the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Key<'a> {
    Value(&'a str),
    Unknown,
    RolledUp,
}

impl Key<'_> {
    fn is_special(&self) -> bool {
        !matches!(self, Self::Value(_))
    }

    fn wire(&self) -> UsageGroupKey {
        match self {
            Self::Value(value) => UsageGroupKey::Value(first_line(value, 256)),
            Self::Unknown => UsageGroupKey::Unknown,
            Self::RolledUp => UsageGroupKey::RolledUp,
        }
    }
}

fn optional(value: Option<&str>) -> Key<'_> {
    value.map_or(Key::Unknown, Key::Value)
}

type Model<'a> = (&'a str, &'a str);

/// What a row (or a rolled-up day) is grouped by.
struct Facts<'a> {
    day: &'a str,
    provider: &'a str,
    model: &'a str,
    project: Key<'a>,
    thread: Key<'a>,
    role: Key<'a>,
    purpose: Key<'a>,
}

/// The totals of every dimension, as the rows add to them.
#[derive(Default)]
struct Sums<'a> {
    totals: UsageTotals,
    days: BTreeMap<&'a str, UsageTotals>,
    providers: HashMap<&'a str, UsageTotals>,
    models: HashMap<Model<'a>, UsageTotals>,
    projects: HashMap<Key<'a>, UsageTotals>,
    threads: HashMap<Key<'a>, UsageTotals>,
    roles: HashMap<Key<'a>, UsageTotals>,
    purposes: HashMap<Key<'a>, UsageTotals>,
    /// By provider, model and day, so that a model's days come out in order.
    model_days: BTreeMap<(&'a str, &'a str, &'a str), UsageTotals>,
    matrix: HashMap<(Key<'a>, &'a str, &'a str), UsageTotals>,
    /// The first-token times of the retained requests, for the percentiles.
    latency: Latency<'a>,
}

impl<'a> Sums<'a> {
    fn add(&mut self, facts: &Facts<'a>, one: &UsageTotals) {
        merge(&mut self.totals, one);
        merge(self.days.entry(facts.day).or_default(), one);
        merge(self.providers.entry(facts.provider).or_default(), one);
        merge(
            self.models
                .entry((facts.provider, facts.model))
                .or_default(),
            one,
        );
        merge(self.projects.entry(facts.project).or_default(), one);
        merge(self.threads.entry(facts.thread).or_default(), one);
        merge(self.roles.entry(facts.role).or_default(), one);
        merge(self.purposes.entry(facts.purpose).or_default(), one);
        merge(
            self.model_days
                .entry((facts.provider, facts.model, facts.day))
                .or_default(),
            one,
        );
        merge(
            self.matrix
                .entry((facts.project, facts.provider, facts.model))
                .or_default(),
            one,
        );
    }
}

/// Reads the period and reduces it.
///
/// # Errors
/// The database cannot be read, or kept changing under the read.
pub(super) fn usage_analysis(
    database: &Database,
    range: UsageRange,
    pricing: &UsagePricing,
    filter: &UsageFilter,
) -> Result<UsageAnalysis, WorkbenchError> {
    let clock = database.usage_local_clock().map_err(storage_error)?;
    let from = first_day(range, &clock.today).unwrap_or_else(|| "0000-01-01".to_owned());
    let resolved = Resolved::new(database, filter, &clock.today)?;
    let (requests, daily) = consistent_rows(
        || database.usage_daily_between(&from, &clock.today),
        || database.usage_requests_in_days(&from, &clock.today),
    )?;
    Ok(analyse(
        range,
        &from,
        &clock.today,
        (&requests, &daily),
        pricing,
        &resolved,
    ))
}

/// The cost a group ranks by: recorded or current, then its tokens.
fn weight(totals: &UsageTotals, current: bool) -> (u64, u64) {
    let cost = if current {
        totals.current.as_ref().map_or(0, |c| c.cost_micro_usd)
    } else {
        totals.recorded_cost_micro_usd
    };
    (cost, totals.input_tokens + totals.output_tokens)
}

fn sorted<K: Ord>(groups: HashMap<K, UsageTotals>) -> Vec<(K, UsageTotals)> {
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by(|left, right| left.0.cmp(&right.0));
    groups
}

/// The indices of the groups to list, best recorded cost first: the first `limit` by each
/// cost, and every group `special` names. `items` are in key order, which settles ties.
fn select<K>(items: &[(K, UsageTotals)], limit: usize, special: impl Fn(&K) -> bool) -> Vec<usize> {
    let mut by_recorded: Vec<usize> = (0..items.len()).collect();
    by_recorded.sort_by(|&a, &b| weight(&items[b].1, false).cmp(&weight(&items[a].1, false)));
    let mut by_current = by_recorded.clone();
    by_current.sort_by(|&a, &b| weight(&items[b].1, true).cmp(&weight(&items[a].1, true)));
    let mut keep = vec![false; items.len()];
    for index in by_recorded
        .iter()
        .take(limit)
        .chain(by_current.iter().take(limit))
    {
        keep[*index] = true;
    }
    for (index, (key, _)) in items.iter().enumerate() {
        keep[index] |= special(key);
    }
    by_recorded.retain(|index| keep[*index]);
    by_recorded
}

/// The listed groups, in the order of `kept`, and the sum of the others.
struct Folded<K> {
    listed: Vec<(K, UsageTotals)>,
    omitted: u32,
    omitted_totals: UsageTotals,
}

fn fold<K>(items: Vec<(K, UsageTotals)>, kept: &[usize]) -> Folded<K> {
    let mut slots: Vec<Option<(K, UsageTotals)>> = items.into_iter().map(Some).collect();
    let listed: Vec<(K, UsageTotals)> = kept.iter().filter_map(|&i| slots[i].take()).collect();
    let mut omitted = 0_u32;
    let mut omitted_totals = UsageTotals::default();
    for (_, totals) in slots.into_iter().flatten() {
        omitted += 1;
        merge(&mut omitted_totals, &totals);
    }
    Folded {
        listed,
        omitted,
        omitted_totals,
    }
}

/// The groups of a dimension, `items` being in key order, with the first-token percentiles of
/// each listed group from `observed`.
fn groups<'a>(
    items: Vec<(Key<'a>, UsageTotals)>,
    observed: &mut HashMap<Key<'a>, Vec<u32>>,
) -> UsageGroups {
    let kept = select(&items, RANKED_PER_COST, Key::is_special);
    let folded = fold(items, &kept);
    let ttft = ttft_list(&folded.listed, observed);
    UsageGroups {
        groups: folded
            .listed
            .into_iter()
            .map(|(key, totals)| UsageGroup {
                key: key.wire(),
                totals,
            })
            .collect(),
        ttft,
        omitted: folded.omitted,
        omitted_totals: folded.omitted_totals,
    }
}

/// The percentiles of each listed group, in order; empty when no request observed a first-token
/// time, so that an answer without latency does not carry a list of nones.
fn ttft_list<K: Hash + Eq>(
    listed: &[(K, UsageTotals)],
    observed: &mut HashMap<K, Vec<u32>>,
) -> Vec<Option<TtftQuantiles>> {
    if observed.is_empty() {
        return Vec::new();
    }
    listed
        .iter()
        .map(|(key, _)| ttft_of(observed, key))
        .collect()
}

fn model_ref(&(provider, model): &Model<'_>) -> UsageModelRef {
    UsageModelRef {
        provider: first_line(provider, 256),
        model: first_line(model, 256),
    }
}

/// The matrix of the `rows` projects by the `columns` models; what falls outside either is
/// folded into the last cell of its row and into `other_projects`.
fn matrix<'a>(
    cells_by_key: HashMap<(Key<'a>, &'a str, &'a str), UsageTotals>,
    rows: &[Key<'a>],
    columns: &[Model<'a>],
    (projects, models): (usize, usize),
) -> UsageMatrix {
    let width = columns.len() + 1;
    let mut cells = vec![UsageTotals::default(); rows.len() * width];
    let mut other = vec![UsageTotals::default(); width];
    let mut other_used = false;
    for ((project, provider, model), totals) in cells_by_key {
        let column = columns
            .iter()
            .position(|column| *column == (provider, model))
            .unwrap_or(columns.len());
        match rows.iter().position(|row| *row == project) {
            Some(row) => merge(&mut cells[row * width + column], &totals),
            None => {
                merge(&mut other[column], &totals);
                other_used = true;
            }
        }
    }
    UsageMatrix {
        projects: rows.iter().map(Key::wire).collect(),
        models: columns.iter().map(model_ref).collect(),
        cells,
        other_projects: if other_used { other } else { Vec::new() },
        projects_omitted: u32::try_from(projects - rows.len()).unwrap_or(u32::MAX),
        models_omitted: u32::try_from(models - columns.len()).unwrap_or(u32::MAX),
    }
}

/// The pure reduction of ledger rows. Only the rows `filter` counts are summed.
fn analyse(
    range: UsageRange,
    from: &str,
    today: &str,
    (requests, daily): (&[UsageRequestRow], &[UsageDailyRow]),
    pricing: &UsagePricing,
    filter: &Resolved,
) -> UsageAnalysis {
    // A thread owns the retained detail of the last `THREAD_USAGE_DAYS` days only, the same
    // window a thread filter counts in, whether or not one is set: older detail is still
    // counted (in the totals and at its own price) but is not attributed to a named thread.
    let thread_floor =
        day_number(today).map(|today| day_label(today - i64::from(THREAD_USAGE_DAYS) + 1));
    let mut pricer = CurrentPricer::new(pricing);
    let mut sums = Sums {
        totals: UsageTotals {
            current: Some(Default::default()),
            ..UsageTotals::default()
        },
        ..Sums::default()
    };
    let mut rolled_up_requests_excluded = 0_u64;
    let mut older_requests_excluded = 0_u64;
    let mut first_with_data: Option<&str> = None;
    for row in requests {
        first_with_data = earlier(first_with_data, row.day.as_str());
        if !filter.request(row) {
            older_requests_excluded += u64::from(filter.left_out_by_age(row));
            continue;
        }
        let record = &row.record;
        let mut one = UsageTotals::default();
        add_request(&mut one, row);
        one.current = Some(pricer.request(row));
        let facts = Facts {
            day: &row.day,
            provider: &record.provider,
            model: &record.model,
            project: optional(row.project_id.as_deref()),
            thread: if thread_floor
                .as_deref()
                .is_some_and(|floor| row.day.as_str() < floor)
            {
                Key::RolledUp
            } else {
                optional(row.thread_id.as_deref())
            },
            role: optional(record.role.as_deref()),
            purpose: optional(record.purpose.as_deref()),
        };
        sums.add(&facts, &one);
        if let Some(ttft) = record.ttft_ms {
            sums.latency
                .observe(&facts, &record.request_id, ttft, record.duration_ms);
        }
    }
    for row in daily {
        first_with_data = earlier(first_with_data, row.day.as_str());
        if !filter.daily(row) {
            if filter.daily_left_out_by_thread(row) {
                rolled_up_requests_excluded += row.request_count;
            }
            continue;
        }
        let mut one = UsageTotals::default();
        add_daily(&mut one, row);
        one.current = Some(pricer.daily(row));
        sums.add(
            &Facts {
                day: &row.day,
                provider: &row.provider,
                model: &row.model,
                project: optional(row.project_id.as_deref()),
                thread: Key::RolledUp,
                role: optional(row.role.as_deref()),
                purpose: optional(row.purpose.as_deref()),
            },
            &one,
        );
    }
    finish(
        (range, from, today, first_with_data),
        sums,
        (rolled_up_requests_excluded, older_requests_excluded),
    )
}

fn finish(
    (range, from, today, first_with_data): (UsageRange, &str, &str, Option<&str>),
    sums: Sums<'_>,
    (rolled_up_requests_excluded, older_requests_excluded): (u64, u64),
) -> UsageAnalysis {
    let days_total = sums.days.len();
    let days_omitted = days_total.saturating_sub(MAX_USAGE_DAYS);
    let mut days: Vec<(&str, UsageTotals)> = sums.days.into_iter().collect();
    days.drain(..days_omitted);
    let listed_days: Vec<&str> = days.iter().map(|(day, _)| *day).collect();
    let oldest_listed = days
        .get(days.len().saturating_sub(MAX_ANALYSIS_SERIES_DAYS))
        .map(|(day, _)| *day);

    let models = sorted(sums.models);
    let project_items = sorted(sums.projects);
    let matrix_rows: Vec<Key<'_>> = select(&project_items, MATRIX_ROWS_PER_COST, Key::is_special)
        .into_iter()
        .map(|index| project_items[index].0)
        .collect();
    // The series are ranked over the days they cover, which are the days the chart draws, so
    // that the models listed are the ones that lead in what is shown.
    let mut in_window: HashMap<Model<'_>, UsageTotals> = HashMap::new();
    for ((provider, model, day), totals) in &sums.model_days {
        if oldest_listed.is_none_or(|oldest| *day >= oldest) {
            merge(in_window.entry((provider, model)).or_default(), totals);
        }
    }
    let windowed = sorted(in_window);
    let series: Vec<Model<'_>> = select(&windowed, SERIES_PER_COST, |_| false)
        .into_iter()
        .map(|index| windowed[index].0)
        .collect();
    let matrix_columns: Vec<Model<'_>> = select(&models, MATRIX_COLUMNS_PER_COST, |_| false)
        .into_iter()
        .map(|index| models[index].0)
        .collect();
    debug_assert!(matrix_rows.len() <= MAX_ANALYSIS_MATRIX_ROWS);
    debug_assert!(matrix_columns.len() <= MAX_ANALYSIS_MATRIX_COLUMNS);
    let matrix = matrix(
        sums.matrix,
        &matrix_rows,
        &matrix_columns,
        (project_items.len(), models.len()),
    );

    let mut model_days: HashMap<Model<'_>, Vec<UsageDay>> =
        series.iter().map(|model| (*model, Vec::new())).collect();
    for ((provider, model, day), totals) in sums.model_days {
        if oldest_listed.is_some_and(|oldest| day < oldest) {
            continue;
        }
        if let Some(listed) = model_days.get_mut(&(provider, model)) {
            listed.push(UsageDay {
                day: first_line(day, 16),
                totals,
            });
        }
    }

    let kept = select(&models, RANKED_PER_COST, |_| false);
    let folded = fold(models, &kept);
    let mut latency = sums.latency;
    let model_ttft = ttft_list(&folded.listed, &mut latency.models);
    UsageAnalysis {
        range,
        from_day: if range == UsageRange::AllTime {
            first_with_data.unwrap_or(today).to_owned()
        } else {
            from.to_owned()
        },
        to_day: today.to_owned(),
        totals: sums.totals,
        days: days
            .into_iter()
            .map(|(day, totals)| UsageDay {
                day: first_line(day, 16),
                totals,
            })
            .collect(),
        days_omitted: u32::try_from(days_omitted).unwrap_or(u32::MAX),
        providers: groups(
            sorted(
                sums.providers
                    .into_iter()
                    .map(|(provider, totals)| (Key::Value(provider), totals))
                    .collect(),
            ),
            &mut latency.providers,
        ),
        models: UsageModelGroups {
            models: folded
                .listed
                .into_iter()
                .map(|((provider, model), totals)| UsageModel {
                    provider: first_line(provider, 256),
                    model: first_line(model, 256),
                    totals,
                })
                .collect(),
            ttft: model_ttft,
            omitted: folded.omitted,
            omitted_totals: folded.omitted_totals,
        },
        projects: groups(project_items, &mut latency.projects),
        threads: groups(sorted(sums.threads), &mut latency.threads),
        roles: groups(sorted(sums.roles), &mut latency.roles),
        purposes: groups(sorted(sums.purposes), &mut latency.purposes),
        model_days: series
            .iter()
            .filter_map(|model| {
                let days = model_days.remove(model)?;
                Some(UsageModelDays {
                    model: model_ref(model),
                    days,
                })
            })
            .collect(),
        model_days_from: oldest_listed
            .map(|day| first_line(day, 16))
            .unwrap_or_default(),
        matrix,
        latency: latency.summary(&listed_days),
        rolled_up_requests_excluded,
        older_requests_excluded,
    }
}

#[cfg(test)]
mod tests;
