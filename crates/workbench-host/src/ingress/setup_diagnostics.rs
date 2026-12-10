//! The only producer of local setup diagnostic views. Refs are deliberately
//! separate from generic diagnostic operations and never enter a receipt.
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use runtime::AgentRuntime;
use sha2::{Digest, Sha256};
use storage::{
    issue_submissions::{ExactFailure, SetupBinding},
    usage::FailedAttempt,
};
use workbench_authority::{IngressContext, VerifiedConnection};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    ids::{OperationId, ProjectId},
    namespaces::diagnostics::{
        GetSetupSummary, MAX_SETUP_SUMMARY_BYTES, SetupFailureCandidate, SetupFailureList,
        SetupFailureScope, SetupSummaryView,
    },
};
use workspace_state::SidebarStore;

use super::CommandHost;
use crate::{
    areas::settings::SettingsArea,
    issue_submission::{SetupGrant, SetupIdentity, SetupSource},
    setup_diagnostics::{SelectedFailure, SetupFailureSummary, to_issue_input},
};

const MAX_LISTS: usize = 64;
const MAX_SUMMARIES: usize = 64;

type Summaries = Arc<Mutex<VecDeque<Arc<Summary>>>>;

#[derive(Default, Clone)]
pub(super) struct SetupDiagnostics {
    lists: Arc<Mutex<VecDeque<CandidateList>>>,
    summaries: Summaries,
}

#[derive(Clone)]
struct Source {
    scope: SetupFailureScope,
    root: String,
    request: String,
    evidence: SelectedFailure,
}

struct CandidateList {
    owner: VerifiedConnection,
    id: OperationId,
    scope: SetupFailureScope,
    rows: Vec<(OperationId, Source)>,
}

pub(super) struct Summary {
    owner: VerifiedConnection,
    id: OperationId,
    source: Option<Source>,
    evidence: SetupFailureSummary,
    pub(super) text: String,
}

impl Summary {
    pub(super) fn require_live(&self) -> Result<(), WorkbenchError> {
        self.owner
            .matches(self.owner.epoch())
            .then_some(())
            .ok_or_else(missing)
    }

    /// Identifies this summary's settings reading and selected source without
    /// keeping any of their text.
    fn fingerprint(&self) -> String {
        let source = self
            .source
            .as_ref()
            .map(|s| (&s.scope, &s.root, &s.request, &s.evidence));
        format!(
            "{:x}",
            Sha256::digest(format!(
                "{}\n{:?}\n{:?}",
                self.id.as_str(),
                self.evidence.settings(),
                source
            ))
        )
    }
}

fn next_ref() -> OperationId {
    OperationId::new(uuid::Uuid::new_v4().to_string()).expect("UUID operation ref")
}

fn remember<T>(items: &mut VecDeque<T>, limit: usize, item: T) {
    if items.len() == limit {
        items.pop_front();
    }
    items.push_back(item);
}

fn missing() -> WorkbenchError {
    WorkbenchError::new(
        ErrorCode::NotFound,
        "The setup diagnostic evidence is unavailable. Select it again.",
        RetryAdvice::UserActionRequired,
    )
}

fn local(context: Option<&IngressContext>) -> Result<VerifiedConnection, WorkbenchError> {
    context
        .filter(|c| c.authorize().is_ok() && c.authority().is_verified_local())
        .and_then(|c| c.authority().connection())
        .ok_or_else(missing)
}

fn matches(owner: &VerifiedConnection, actor: &VerifiedConnection) -> bool {
    actor.matches(owner.epoch())
        && owner.matches(actor.epoch())
        && actor.principal() == owner.principal()
}

impl CommandHost {
    pub(super) fn list_setup_failures(
        &self,
        scope: &SetupFailureScope,
        context: Option<&IngressContext>,
    ) -> Result<SetupFailureList, WorkbenchError> {
        let owner = local(context)?;
        let (root, rows) = self.setup_failure_rows(scope, None)?;
        let mut list = CandidateList {
            owner,
            id: next_ref(),
            scope: scope.clone(),
            rows: Vec::new(),
        };
        let candidates = rows
            .into_iter()
            .map(|row| {
                let failure_ref = next_ref();
                let evidence = SelectedFailure::from_attempt(&row);
                list.rows.push((
                    failure_ref.clone(),
                    Source {
                        scope: scope.clone(),
                        root: root.clone(),
                        request: row.request_id,
                        evidence,
                    },
                ));
                SetupFailureCandidate {
                    failure_ref,
                    class: evidence.class(),
                    at_utc: evidence.at_utc(),
                }
            })
            .collect();
        if !list.owner.matches(list.owner.epoch()) {
            return Err(missing());
        }
        let list_ref = list.id.clone();
        remember(
            &mut self.setup_diagnostics.lists.lock().unwrap(),
            MAX_LISTS,
            list,
        );
        Ok(SetupFailureList {
            list_ref,
            candidates,
        })
    }

    pub(super) fn get_setup_summary(
        &self,
        request: &GetSetupSummary,
        context: Option<&IngressContext>,
    ) -> Result<SetupSummaryView, WorkbenchError> {
        let owner = local(context)?;
        let source = request
            .selection
            .as_ref()
            .map(|s| {
                let lists = self.setup_diagnostics.lists.lock().unwrap();
                lists
                    .iter()
                    .find(|list| {
                        list.id == s.list_ref
                            && list.scope == s.scope
                            && matches(&list.owner, &owner)
                    })
                    .and_then(|list| list.rows.iter().find(|(id, _)| *id == s.failure_ref))
                    .map(|(_, source)| source.clone())
                    .ok_or_else(missing)
            })
            .transpose()?;
        self.check_source(source.as_ref())?;
        let evidence = SetupFailureSummary::new(
            self.areas.settings.setup_evidence(),
            source.as_ref().map(|s| s.evidence),
        );
        let text = evidence.render();
        if text.len() > MAX_SETUP_SUMMARY_BYTES || !owner.matches(owner.epoch()) {
            return Err(missing());
        }
        let summary_ref = next_ref();
        let summary = Arc::new(Summary {
            owner,
            id: summary_ref.clone(),
            source,
            evidence,
            text: text.clone(),
        });
        remember(
            &mut self.setup_diagnostics.summaries.lock().unwrap(),
            MAX_SUMMARIES,
            summary,
        );
        let issue_reporting = self
            .areas
            .improvement
            .issue_submission()
            .and_then(|service| service.setup_reporting());
        Ok(SetupSummaryView {
            summary_ref,
            text,
            issue_reporting,
        })
    }

    pub(super) fn authorized_setup_summary(
        &self,
        id: &OperationId,
        context: Option<&IngressContext>,
    ) -> Result<Arc<Summary>, WorkbenchError> {
        let actor = local(context)?;
        let summary = self
            .setup_diagnostics
            .summaries
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id == *id && matches(&s.owner, &actor))
            .cloned()
            .ok_or_else(missing)?;
        self.check_source(summary.source.as_ref())?;
        if !matches(&summary.owner, &actor) {
            return Err(missing());
        }
        Ok(summary)
    }

    /// Host-only entry for a future prepare-only consumer. No call into the
    /// issue submission service (including its configuration or auth gates).
    pub fn setup_issue_input(
        &self,
        context: &IngressContext,
        summary_ref: &OperationId,
    ) -> Result<Option<issue_report::IssueDraftInput>, WorkbenchError> {
        let summary = self.authorized_setup_summary(summary_ref, Some(context))?;
        to_issue_input(&summary.evidence).map_err(|_| {
            WorkbenchError::new(
                ErrorCode::Internal,
                "The setup issue input is invalid.",
                RetryAdvice::Never,
            )
        })
    }

    /// What the issue submission service consults to authorize and re-check a
    /// setup summary. It reads current state when asked, so it is built for
    /// each ingress call instead of being kept.
    pub(super) fn setup_handle(&self) -> Arc<dyn SetupSource> {
        let runtime = self.service.runtime();
        Arc::new(SetupHandle {
            diagnostics: self.setup_diagnostics.clone(),
            settings: self.areas.settings.clone(),
            runtime: runtime.clone(),
            sidebar: self.lane_sidebar_path.clone(),
            entries: self.projects.entries(),
            setup_workspace: runtime.setup_workspace().map(Path::to_path_buf),
        })
    }

    fn check_source(&self, source: Option<&Source>) -> Result<(), WorkbenchError> {
        if let Some(source) = source {
            let (root, rows) = self.setup_failure_rows(&source.scope, Some(&source.request))?;
            if root != source.root
                || !rows
                    .first()
                    .is_some_and(|row| SelectedFailure::from_attempt(row) == source.evidence)
            {
                return Err(missing());
            }
        }
        Ok(())
    }

    fn setup_failure_rows(
        &self,
        scope: &SetupFailureScope,
        exact: Option<&str>,
    ) -> Result<(String, Vec<FailedAttempt>), WorkbenchError> {
        let runtime = self.service.runtime();
        // The command directory remembers roots for existing runs. On a
        // composed core also require the current registration, not a cached
        // entry left over after removal or reassignment of a project.
        let sidebar = if self.lane_sidebar_path.is_some() {
            Some(
                self.areas
                    .workspace
                    .project_entries()
                    .map_err(|_| missing())?
                    .into_iter()
                    .map(|(id, path, _)| (id, path))
                    .collect(),
            )
        } else {
            None
        };
        locate(
            &Registry {
                entries: self.projects.entries(),
                sidebar,
                setup_workspace: runtime.setup_workspace().map(Path::to_path_buf),
            },
            runtime,
            scope,
            exact,
        )
    }
}

/// The registrations a failed attempt's project is checked against.
struct Registry {
    entries: Vec<(ProjectId, PathBuf)>,
    /// The shared sidebar's current projects, on a host that has one.
    sidebar: Option<Vec<(ProjectId, PathBuf)>>,
    setup_workspace: Option<PathBuf>,
}

fn locate(
    registry: &Registry,
    runtime: &AgentRuntime,
    scope: &SetupFailureScope,
    exact: Option<&str>,
) -> Result<(String, Vec<FailedAttempt>), WorkbenchError> {
    let entries = &registry.entries;
    let root = entries
        .iter()
        .find(|(id, _)| id == &scope.project)
        .map(|(_, path)| path.clone())
        .ok_or_else(missing)?;
    let canonical = root.canonicalize().map_err(|_| missing())?;
    if scope.project == crate::setup::project()
        || registry.setup_workspace.as_deref() == Some(canonical.as_path())
        || entries.iter().any(|(id, path)| {
            id != &scope.project
                && (path == &canonical || path.canonicalize().is_ok_and(|p| p == canonical))
        })
    {
        return Err(missing());
    }
    if registry.sidebar.as_ref().is_some_and(|sidebar| {
        !sidebar
            .iter()
            .any(|(id, path)| id == &scope.project && *path == root)
    }) {
        return Err(missing());
    }
    let root = canonical.to_str().ok_or_else(missing)?;
    // The SQL checks tombstones and ownership in the same snapshot as evidence.
    let rows = runtime
        .with_storage_reader(|db| {
            db.scoped_failed_attempts(
                scope.project.as_str(),
                root,
                scope.thread.as_str(),
                scope.run.as_str(),
                exact,
            )
        })
        .map_err(|_| missing())?
        .flatten()
        .ok_or_else(missing)?;
    Ok((root.to_owned(), rows))
}

struct SetupHandle {
    diagnostics: SetupDiagnostics,
    settings: SettingsArea,
    runtime: AgentRuntime,
    sidebar: Option<PathBuf>,
    entries: Vec<(ProjectId, PathBuf)>,
    setup_workspace: Option<PathBuf>,
}

impl SetupHandle {
    fn summary(&self, id: &str, actor: &VerifiedConnection) -> Option<Arc<Summary>> {
        self.diagnostics
            .summaries
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id.as_str() == id && matches(&s.owner, actor))
            .cloned()
    }

    fn registry(&self) -> Option<Registry> {
        let sidebar = match &self.sidebar {
            Some(path) => Some(
                SidebarStore::new(path.clone())
                    .read_unlocked()
                    .ok()?
                    .sidebar
                    .projects
                    .iter()
                    .filter_map(|p| {
                        Some((ProjectId::new(p.id.to_string()).ok()?, p.repo_root.clone()))
                    })
                    .collect(),
            ),
            None => None,
        };
        Some(Registry {
            entries: self.entries.clone(),
            sidebar,
            setup_workspace: self.setup_workspace.clone(),
        })
    }

    /// `None` unless the summary's settings reading and its selected failure
    /// are exactly as they were when the summary was issued.
    fn assess(&self, actor: &VerifiedConnection, summary: Arc<Summary>) -> Option<SetupGrant> {
        // The file may have been saved elsewhere since the snapshot was read, so the
        // bytes on disk now are compared too. This runs outside any ledger transaction.
        if !matches(&summary.owner, actor)
            || self.settings.setup_evidence() != *summary.evidence.settings()
            || self.settings.saved_revision_on_disk().as_deref()
                != summary.evidence.settings().saved_revision()
        {
            return None;
        }
        let exact = match &summary.source {
            Some(source) => {
                let (root, rows) = locate(
                    &self.registry()?,
                    &self.runtime,
                    &source.scope,
                    Some(&source.request),
                )
                .ok()?;
                let evidence = source.evidence;
                if root != source.root
                    || rows.len() != 1
                    || SelectedFailure::from_attempt(&rows[0]) != evidence
                {
                    return None;
                }
                Some(ExactFailure {
                    project_id: source.scope.project.as_str().to_owned(),
                    project_root: root,
                    thread: source.scope.thread.as_str().to_owned(),
                    run: source.scope.run.as_str().to_owned(),
                    request_id: source.request.clone(),
                    matches: Arc::new(move |row| SelectedFailure::from_attempt(row) == evidence),
                })
            }
            None => None,
        };
        let input = to_issue_input(&summary.evidence).ok()?;
        let identity = SetupIdentity {
            summary_ref: summary.id.as_str().to_owned(),
            fingerprint: summary.fingerprint(),
            selected: exact.is_some(),
        };
        let (table, settings) = (self.diagnostics.summaries.clone(), self.settings.clone());
        let live = Arc::new(move || summary_is_live(&table, &settings, &summary));
        Some(SetupGrant::new(identity, input, live, exact))
    }
}

/// Memory-only: it also runs inside the ledger's write transaction.
fn summary_is_live(table: &Summaries, settings: &SettingsArea, summary: &Arc<Summary>) -> bool {
    summary.owner.matches(summary.owner.epoch())
        && table
            .lock()
            .unwrap()
            .iter()
            .any(|held| Arc::ptr_eq(held, summary))
        && settings.setup_evidence() == *summary.evidence.settings()
}

impl SetupSource for SetupHandle {
    fn summary_text(
        &self,
        actor: &VerifiedConnection,
        summary_ref: &OperationId,
    ) -> Result<String, WorkbenchError> {
        let summary = self
            .summary(summary_ref.as_str(), actor)
            .ok_or_else(missing)?;
        summary.require_live()?;
        Ok(summary.text.clone())
    }

    fn grant(
        &self,
        actor: &VerifiedConnection,
        summary_ref: &OperationId,
    ) -> Result<Option<SetupGrant>, WorkbenchError> {
        let summary = self
            .summary(summary_ref.as_str(), actor)
            .ok_or_else(missing)?;
        Ok(self.assess(actor, summary))
    }

    fn verify(&self, actor: &VerifiedConnection, binding: &SetupBinding) -> Option<SetupGrant> {
        let summary = self.summary(&binding.summary_ref, actor)?;
        let grant = self.assess(actor, summary)?;
        (grant.identity.fingerprint == binding.fingerprint
            && grant.identity.selected == binding.selected)
            .then_some(grant)
    }
}
