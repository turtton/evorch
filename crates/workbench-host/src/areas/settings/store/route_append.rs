//! The automatic additions of a provider save (ADR 0030, #1989): each newly enabled model is
//! appended at the end of the matching routes a role uses, one local insertion at a time.
//!
//! An addition never fails the provider save: what cannot be added is reported with its reason,
//! and the provider is written without it.
use super::ConfigStore;
use crate::areas::settings::bindings;
use catalog::ModelCatalog;
use config::{Config, DEFAULT_ROLE_PROFILE, RouteCandidateConfig};
use runtime::model_grouping::{plan_for_profile, restrict_to_new};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};
use workbench_protocol::{
    ids::OperationId,
    limits::MAX_NAME_BYTES,
    namespaces::settings::{
        MAX_DOCUMENT_BYTES, MAX_ROUTE_APPEND_MODELS, MAX_ROUTE_APPEND_REPORT_BYTES,
        MAX_ROUTE_APPEND_ROWS, MAX_ROUTE_CANDIDATES, ReportScope, RouteAppendReport,
        RouteAppendSkipped, RouteAppendSummary, RouteAppended, RouteEditSkipReason,
    },
    validation::check_line,
};

/// Longest include path a report shows.
const MAX_FILE_BYTES: usize = 2048;

/// The digest of the included files that decide which routes a role uses.
pub(super) type RoutingLayers = [u8; 32];

/// The bounds an addition must stay within.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub(super) document_bytes: usize,
    pub(super) view_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            document_bytes: MAX_DOCUMENT_BYTES,
            view_bytes: bindings::MAX_VIEW_BYTES,
        }
    }
}

/// One route of one role profile, as far as it may be shown. `reason: None` was added.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::areas::settings) struct Row {
    scope: ReportScope,
    route: Option<String>,
    provider: Option<String>,
    models: Vec<String>,
    models_withheld: u32,
    reason: Option<RouteEditSkipReason>,
    file: Option<String>,
}

/// What a provider save did to the routes.
#[derive(Debug, Default, PartialEq)]
pub(in crate::areas::settings) struct RouteAppendPlan {
    rows: Vec<Row>,
    catalog_unavailable: bool,
    catalog_fetched_at: Option<u64>,
}

impl RouteAppendPlan {
    pub(super) fn has_added(&self) -> bool {
        self.rows.iter().any(|row| row.reason.is_none())
    }

    /// The rows that were to be added were not written.
    pub(super) fn skip_added(&mut self, reason: RouteEditSkipReason) {
        for row in &mut self.rows {
            row.reason.get_or_insert(reason);
        }
    }

    /// The counts and the rows of the operation `id`.
    pub(in crate::areas::settings) fn into_report(
        self,
        id: OperationId,
    ) -> (RouteAppendSummary, RouteAppendReport) {
        let count = |added: bool| {
            let rows = self.rows.iter().filter(|row| row.reason.is_none() == added);
            u32::try_from(rows.count()).unwrap_or(u32::MAX)
        };
        let summary = RouteAppendSummary {
            added: count(true),
            skipped: count(false),
            catalog_unavailable: self.catalog_unavailable,
        };
        let report = pack_report(id, self.catalog_fetched_at, &self.rows);
        (summary, report)
    }
}

/// A plan with the text to write for it, when something was added.
pub(super) struct Planned {
    pub(super) plan: RouteAppendPlan,
    /// The provider save's text with the additions, and the included files it was judged with.
    pub(super) addition: Option<(String, RoutingLayers)>,
}

enum Match {
    Add(RouteCandidateConfig),
    Several(Vec<String>),
}

struct Item {
    scope: String,
    route: String,
    found: Match,
}

struct Skip {
    reason: RouteEditSkipReason,
    file: Option<PathBuf>,
}

impl From<RouteEditSkipReason> for Skip {
    fn from(reason: RouteEditSkipReason) -> Self {
        Self { reason, file: None }
    }
}

impl ConfigStore {
    /// The included files that define routes, role profiles or role bindings, with their
    /// bytes: a change of one can change what an addition may touch.
    pub(super) fn routing_layers(&self, text: &str) -> RoutingLayers {
        let Ok(report) = config::inspect_includes(&self.options(), Some(text)) else {
            return [0; 32];
        };
        let mut digest = Sha256::new();
        for path in report.files {
            let bytes = std::fs::read(&path).unwrap_or_else(|_| b"\0unreadable".to_vec());
            if !defines_routing(&bytes) {
                continue;
            }
            for part in [path.as_os_str().as_encoded_bytes(), &bytes] {
                digest.update((part.len() as u64).to_be_bytes());
                digest.update(part);
            }
        }
        digest.finalize().into()
    }

    /// Plans the additions for the provider `name` in `text`, the file as the provider save
    /// writes it. `None` when the save newly enables no model.
    pub(super) fn plan_route_append(
        &self,
        before: &Config,
        original_name: Option<&str>,
        name: &str,
        catalog: Option<&ModelCatalog>,
        text: &str,
        limits: Limits,
    ) -> Option<Planned> {
        // Taken before anything of the included files is read for the additions.
        let layers = self.routing_layers(text);
        let effective = self.compose(text).ok()?;
        let enabled = |config: &Config, profile: &str| -> BTreeSet<String> {
            config
                .providers
                .get(profile)
                .map(|profile| profile.enabled_model_ids().into_iter().collect())
                .unwrap_or_default()
        };
        let new: BTreeSet<String> = enabled(&effective, name)
            .difference(&enabled(before, original_name.unwrap_or(name)))
            .cloned()
            .collect();
        if new.is_empty() {
            return None;
        }
        let Some(catalog) = catalog else {
            return Some(Planned {
                plan: RouteAppendPlan {
                    catalog_unavailable: true,
                    ..RouteAppendPlan::default()
                },
                addition: None,
            });
        };
        let items = matches(&effective, name, &new, catalog);
        let local = Config::load_standalone_text(text).ok();
        let additions: Vec<(String, String)> = items
            .iter()
            .filter(|item| matches!(item.found, Match::Add(_)))
            .map(|item| (item.scope.clone(), item.route.clone()))
            .collect();
        let owners = config::routes_defining_files(&self.options(), text, &additions);

        let mut accepted_text = text.to_owned();
        let mut accepted = effective.clone();
        let mut expected = effective.clone();
        let mut changed = BTreeSet::new();
        let mut outcomes: Vec<Option<Skip>> = Vec::with_capacity(items.len());
        for item in &items {
            let Match::Add(candidate) = &item.found else {
                outcomes.push(Some(RouteEditSkipReason::SeveralModelsMatch.into()));
                continue;
            };
            let owner = match &owners {
                Ok(owners) => owners
                    .get(&(item.scope.clone(), item.route.clone()))
                    .map(|file| Some(file.clone())),
                // Ownership that cannot be read is assumed.
                Err(_) => Some(None),
            };
            if let Some(file) = owner {
                outcomes.push(Some(Skip {
                    reason: RouteEditSkipReason::IncludedFile,
                    file,
                }));
                continue;
            }
            match self.try_append(
                &accepted_text,
                &accepted,
                local.as_ref(),
                item,
                candidate,
                limits,
            ) {
                Ok((next_text, next)) => {
                    accepted_text = next_text;
                    accepted = next;
                    push_candidate(&mut expected, &item.scope, &item.route, candidate);
                    changed.insert(item.scope.clone());
                    outcomes.push(None);
                }
                Err(reason) => outcomes.push(Some(reason.into())),
            }
        }
        let added = !changed.is_empty();
        let holds = added && self.additions_hold(&accepted_text, &expected, &changed, limits);
        if added && !holds {
            for outcome in &mut outcomes {
                outcome.get_or_insert_with(|| RouteEditSkipReason::UneditableForm.into());
            }
        }

        let shown = Shown {
            local: local.as_ref(),
            redactor: secret_guard::SecretRedactor::from_env(),
        };
        let rows = items
            .iter()
            .zip(outcomes)
            .map(|(item, skip)| shown.row(item, name, skip))
            .collect();
        let fetched = catalog
            .fetched_at()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|since| since.as_secs());
        Some(Planned {
            plan: RouteAppendPlan {
                rows,
                catalog_unavailable: false,
                catalog_fetched_at: fetched,
            },
            addition: holds.then_some((accepted_text, layers)),
        })
    }

    /// One candidate on top of what was accepted so far; the new text and what it composes, or
    /// why it is left out.
    fn try_append(
        &self,
        text: &str,
        effective: &Config,
        local: Option<&Config>,
        item: &Item,
        candidate: &RouteCandidateConfig,
        limits: Limits,
    ) -> Result<(String, Config), RouteEditSkipReason> {
        let (scope, route) = (item.scope.as_str(), item.route.as_str());
        let current = route_of(effective, scope, route).ok_or(RouteEditSkipReason::NameConflict)?;
        if current.len() >= MAX_ROUTE_CANDIDATES {
            return Err(RouteEditSkipReason::CandidateLimit);
        }
        let local = local.ok_or(RouteEditSkipReason::UneditableForm)?;
        if route_of(local, scope, route) != Some(current) {
            return Err(RouteEditSkipReason::NameConflict);
        }
        let next = config::append_route_candidate(text, scope, route, candidate)
            .filter(|next| config::is_single_insertion(text, next))
            .ok_or(RouteEditSkipReason::UneditableForm)?;
        if next.len() > limits.document_bytes
            || !bindings::view_fits(&next, scope, limits.view_bytes)
        {
            return Err(RouteEditSkipReason::SizeLimit);
        }
        let mut expected = effective.clone();
        push_candidate(&mut expected, scope, route, candidate);
        let composed = self
            .compose(&next)
            .and_then(|composed| self.strict_check(&next).map(|()| composed))
            .map_err(|_| RouteEditSkipReason::UneditableForm)?;
        if composed == expected {
            return Ok((next, composed));
        }
        // When the file alone holds the addition, another layer is what differs.
        let written = Config::load_standalone_text(&next).ok();
        let held = written
            .as_ref()
            .and_then(|config| route_of(config, scope, route))
            .is_some_and(|written| written.split_last() == Some((candidate, current.as_slice())));
        Err(if held {
            RouteEditSkipReason::NameConflict
        } else {
            RouteEditSkipReason::UneditableForm
        })
    }

    /// Whether `text` composes exactly `expected` (the provider save's configuration with the
    /// accepted candidates at the end of their routes) within the bounds.
    pub(super) fn additions_hold(
        &self,
        text: &str,
        expected: &Config,
        scopes: &BTreeSet<String>,
        limits: Limits,
    ) -> bool {
        text.len() <= limits.document_bytes
            && self
                .compose(text)
                .is_ok_and(|composed| composed == *expected)
            && self.strict_check(text).is_ok()
            && scopes
                .iter()
                .all(|scope| bindings::view_fits(text, scope, limits.view_bytes))
    }
}

/// Whether an included file defines routes, role profiles or role bindings; one that cannot be
/// read as TOML counts.
fn defines_routing(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .is_none_or(|table| {
            ["routing", "role_profiles", "agents"]
                .iter()
                .any(|key| table.contains_key(*key))
        })
}

/// The routes of every role profile that a newly enabled model matches: `default` first, then
/// the named profiles, each by route name.
fn matches(
    effective: &Config,
    provider: &str,
    new: &BTreeSet<String>,
    catalog: &ModelCatalog,
) -> Vec<Item> {
    let mut items = Vec::new();
    for scope in effective.role_profile_names() {
        let Some(profile) = effective.role_profile_config(Some(&scope)) else {
            continue;
        };
        let plan = restrict_to_new(
            plan_for_profile(
                provider,
                &effective.providers,
                &profile.routing,
                &profile.agents,
                catalog,
            ),
            new,
        );
        let mut routes: BTreeMap<String, Match> = plan
            .additions
            .into_iter()
            .map(|addition| (addition.route, Match::Add(addition.candidate)))
            .collect();
        routes.extend(
            plan.conflicts
                .into_iter()
                .map(|conflict| (conflict.route, Match::Several(conflict.models))),
        );
        items.extend(routes.into_iter().map(|(route, found)| Item {
            scope: scope.clone(),
            route,
            found,
        }));
    }
    items
}

fn route_of<'a>(
    config: &'a Config,
    scope: &str,
    route: &str,
) -> Option<&'a Vec<RouteCandidateConfig>> {
    let routing = if scope == DEFAULT_ROLE_PROFILE {
        &config.routing
    } else {
        &config.role_profiles.get(scope)?.routing
    };
    routing.routes.get(route)
}

fn push_candidate(config: &mut Config, scope: &str, route: &str, candidate: &RouteCandidateConfig) {
    let routing = if scope == DEFAULT_ROLE_PROFILE {
        Some(&mut config.routing)
    } else {
        config
            .role_profiles
            .get_mut(scope)
            .map(|profile| &mut profile.routing)
    };
    if let Some(candidates) = routing.and_then(|routing| routing.routes.get_mut(route)) {
        candidates.push(candidate.clone());
    }
}

/// What a report may say: only what the Settings screens already show, and nothing that looks
/// like a credential. A name only an included file defines for a route or a role profile is
/// not among it.
struct Shown<'a> {
    /// The file's own layer, which the Routing screen shows.
    local: Option<&'a Config>,
    redactor: secret_guard::SecretRedactor,
}

impl Shown<'_> {
    fn text(&self, value: &str, max_bytes: usize) -> Option<String> {
        (check_line("report", value, max_bytes, false).is_ok()
            && self.redactor.redact(value).text == value)
            .then(|| value.to_owned())
    }

    fn scope(&self, scope: &str) -> ReportScope {
        if scope == DEFAULT_ROLE_PROFILE {
            return ReportScope::Default;
        }
        self.local
            .filter(|local| local.role_profiles.contains_key(scope))
            .and_then(|_| self.text(scope, MAX_NAME_BYTES))
            .map_or(ReportScope::Withheld, ReportScope::Named)
    }

    fn row(&self, item: &Item, provider: &str, skip: Option<Skip>) -> Row {
        let models: &[String] = match &item.found {
            Match::Add(candidate) => candidate.model.as_slice(),
            Match::Several(models) => models,
        };
        let shown: Vec<String> = models
            .iter()
            .filter_map(|model| self.text(model, MAX_NAME_BYTES))
            .take(MAX_ROUTE_APPEND_MODELS)
            .collect();
        let route = self
            .local
            .filter(|local| route_of(local, &item.scope, &item.route).is_some())
            .and_then(|_| self.text(&item.route, MAX_NAME_BYTES));
        Row {
            scope: self.scope(&item.scope),
            route,
            provider: self.text(provider, MAX_NAME_BYTES),
            models_withheld: u32::try_from(models.len() - shown.len()).unwrap_or(u32::MAX),
            models: shown,
            reason: skip.as_ref().map(|skip| skip.reason),
            file: skip
                .and_then(|skip| skip.file)
                .and_then(|file| self.text(&file.display().to_string(), MAX_FILE_BYTES)),
        }
    }
}

fn added_row(row: &Row) -> RouteAppended {
    RouteAppended {
        scope: row.scope.clone(),
        route: row.route.clone(),
        provider: row.provider.clone(),
        model: row.models.first().cloned(),
    }
}

fn skipped_row(row: &Row, reason: RouteEditSkipReason) -> RouteAppendSkipped {
    RouteAppendSkipped {
        scope: row.scope.clone(),
        route: row.route.clone(),
        provider: row.provider.clone(),
        models: row.models.clone(),
        models_withheld: row.models_withheld,
        reason,
        file: row.file.clone(),
    }
}

/// The rows that fit a report: first the first skipped row of every reason that occurred, then
/// the others in order, until one does not fit.
fn pack_report(
    operation_id: OperationId,
    catalog_fetched_at: Option<u64>,
    rows: &[Row],
) -> RouteAppendReport {
    let total_added = rows.iter().filter(|row| row.reason.is_none()).count();
    let total_skipped = rows.len() - total_added;
    let count = |count: usize| u32::try_from(count).unwrap_or(u32::MAX);
    // Measured with the largest omitted counts, so the final numbers only take less.
    let mut report = RouteAppendReport {
        operation_id,
        catalog_fetched_at,
        added: Vec::new(),
        skipped: Vec::new(),
        omitted_added: count(total_added),
        omitted_skipped: count(total_skipped),
    };
    let fits = |report: &RouteAppendReport| {
        serde_json::to_vec(report).is_ok_and(|bytes| bytes.len() <= MAX_ROUTE_APPEND_REPORT_BYTES)
    };
    // The index of each row that is in `report.skipped`, to put them back in order.
    let mut kept: Vec<usize> = Vec::new();
    let mut reasons = BTreeSet::new();
    let mut firsts: Vec<(RouteEditSkipReason, usize)> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| Some((row.reason?, index)))
        .filter(|(reason, _)| reasons.insert(*reason))
        .collect();
    firsts.sort_unstable();
    for (reason, index) in firsts {
        let mut row = skipped_row(&rows[index], reason);
        report.skipped.push(row.clone());
        if !fits(&report) {
            report.skipped.pop();
            row.models_withheld = row.models_withheld.saturating_add(count(row.models.len()));
            row.models.clear();
            report.skipped.push(row);
        }
        kept.push(index);
    }
    for (index, row) in rows.iter().enumerate() {
        match row.reason {
            None if report.added.len() < MAX_ROUTE_APPEND_ROWS => {
                report.added.push(added_row(row));
                if !fits(&report) {
                    report.added.pop();
                    break;
                }
            }
            Some(reason)
                if report.skipped.len() < MAX_ROUTE_APPEND_ROWS && !kept.contains(&index) =>
            {
                report.skipped.push(skipped_row(row, reason));
                if !fits(&report) {
                    report.skipped.pop();
                    break;
                }
                kept.push(index);
            }
            _ => {}
        }
    }
    let mut ordered: Vec<(usize, RouteAppendSkipped)> =
        kept.into_iter().zip(report.skipped.drain(..)).collect();
    ordered.sort_by_key(|(index, _)| *index);
    report.skipped = ordered.into_iter().map(|(_, row)| row).collect();
    report.omitted_added = count(total_added - report.added.len());
    report.omitted_skipped = count(total_skipped - report.skipped.len());
    report
}

#[cfg(test)]
mod tests;
