//! The only producer of local setup diagnostic views. Refs are deliberately
//! separate from generic diagnostic operations and never enter a receipt.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use storage::usage::FailedAttempt;
use workbench_authority::{IngressContext, VerifiedConnection};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    ids::OperationId,
    namespaces::diagnostics::{
        GetSetupSummary, MAX_SETUP_SUMMARY_BYTES, SetupFailureCandidate, SetupFailureList,
        SetupFailureScope, SetupSummaryView,
    },
};

use super::CommandHost;
use crate::setup_diagnostics::{SelectedFailure, SetupFailureSummary, to_issue_input};

const MAX_LISTS: usize = 64;
const MAX_SUMMARIES: usize = 64;

#[derive(Default)]
pub(super) struct SetupDiagnostics {
    lists: Mutex<VecDeque<CandidateList>>,
    summaries: Mutex<VecDeque<Arc<Summary>>>,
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
        Ok(SetupSummaryView { summary_ref, text })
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
        let entries = self.projects.entries();
        let root = self.projects.root_of(&scope.project).ok_or_else(missing)?;
        let canonical = root.canonicalize().map_err(|_| missing())?;
        if scope.project == crate::setup::project()
            || runtime.setup_workspace() == Some(canonical.as_path())
            || !entries
                .iter()
                .any(|(id, path)| id == &scope.project && *path == root)
            || entries.iter().any(|(id, path)| {
                id != &scope.project
                    && (path == &canonical || path.canonicalize().is_ok_and(|p| p == canonical))
            })
        {
            return Err(missing());
        }
        // The command directory remembers roots for existing runs. On a
        // composed core also require the current registration, not a cached
        // entry left over after removal or reassignment of a project.
        if self.lane_sidebar_path.is_some()
            && !self
                .areas
                .workspace
                .project_entries()
                .map_err(|_| missing())?
                .iter()
                .any(|(id, path, _)| id == &scope.project && *path == root)
        {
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
}
