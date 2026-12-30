//! Resolves the references a lane report or a question group names.
//!
//! Phase 1 reads only the database, inside the request's read snapshot and under the host lock.
//! Phase 2 reads artifact files and holds no lock, storage reader or runtime.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use event_bus::lane::{LaneArtifactRef, LaneReportArtifactRef};
use runtime::artifacts::ArtifactStore;
use storage::pull_requests::{
    PullRequestKey, PullRequestLink, PullRequestSnapshot, PullRequestState,
};
use storage::ref_targets::{RefTargetFacts, RefTargetKey, RefTargetMiss};
use storage::{Database, StorageError};
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::namespaces::artifacts::ArtifactRef;
use workbench_protocol::namespaces::lanes::{LaneReportRefView, MAX_LANE_REPORT_REFS};
use workbench_protocol::wire::Revision;
use workbench_protocol::{
    MAX_REF_LABEL_BYTES, PullRequestCardView, RefResolution, RefUnavailableReason, ReportRefView,
};

use crate::areas::artifacts::{check_record, metadata, storage_error, thread_matches};
use crate::areas::lanes::report_ref_view;
use crate::areas::pull_requests::{
    diff_totals_view, reference, review_view, state_view, verdict_view,
};
use crate::queries::text;

mod question;
pub(crate) use question::QuestionRefs;

/// Where a test can act in the middle of a resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefHookPoint {
    /// Phase 1 read an active link and has not read its pull request yet.
    AfterLinkRead,
    /// Phase 1 ended and the host lock is released.
    BetweenPhases,
    /// Phase 2 is about to read an artifact's record.
    BeforeLoad,
    /// Phase 1 is about to check the scope of a question's artifact.
    ScopeLookup,
}

/// Set only by tests.
pub type RefHook = Option<Arc<dyn Fn(RefHookPoint) + Send + Sync>>;

pub(crate) fn run_hook(hook: &RefHook, point: RefHookPoint) {
    if let Some(hook) = hook {
        hook(point);
    }
}

/// What a reference names, within the thread that claims it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RefTarget {
    Artifact {
        id: String,
    },
    PullRequest {
        key: PullRequestKey,
    },
    /// The one link a question was asked with; a later link of the same pull request is not it.
    DirectPullRequest {
        key: PullRequestKey,
        link_id: u64,
    },
    LaneReport {
        lane_id: String,
        seq: u64,
    },
    PlanTask {
        task_id: String,
    },
    Reminder {
        id: String,
    },
    Run {
        run_id: String,
    },
}

/// The thread a reference belongs to, and where the projects are.
pub(crate) struct RefScope<'a> {
    pub owner: &'a str,
    pub root_of: &'a dyn Fn(&ProjectId) -> Option<PathBuf>,
}

/// A reference after phase 1.
#[derive(Debug, Clone)]
pub(crate) enum Pending {
    Done(RefResolution),
    /// The database admits it; its files are still to be checked.
    Artifact {
        reference: ArtifactRef,
        indexed: storage::artifact_refs::ArtifactRef,
    },
}

fn unavailable(reason: RefUnavailableReason) -> Pending {
    Pending::Done(RefResolution::Unavailable { reason })
}

/// One entry per (owner thread, target) of one request, so each is looked up and finished once.
#[derive(Default)]
pub(crate) struct Collector {
    memo: BTreeMap<(String, RefTarget), usize>,
    entries: Vec<Pending>,
}

impl Collector {
    /// The index of the entry for `target` in `scope`. A stored value that cannot be read makes
    /// only that entry unreadable; a database that cannot be read fails the request.
    pub(crate) fn collect(
        &mut self,
        db: &Database,
        scope: &RefScope<'_>,
        target: &RefTarget,
        allowed: bool,
        hook: &RefHook,
    ) -> Result<usize, StorageError> {
        let key = (scope.owner.to_owned(), target.clone());
        if let Some(entry) = self.memo.get(&key) {
            return Ok(*entry);
        }
        let pending = match look_up(db, scope, target, allowed, hook) {
            Ok(pending) => pending,
            Err(error) if error.is_data_decode_error() => {
                tracing::warn!("a stored record of a report reference cannot be read");
                unavailable(RefUnavailableReason::Unreadable)
            }
            Err(error) => return Err(error),
        };
        let entry = self.push(pending);
        self.memo.insert(key, entry);
        Ok(entry)
    }

    fn push(&mut self, pending: Pending) -> usize {
        self.entries.push(pending);
        self.entries.len() - 1
    }

    pub(crate) fn into_entries(self) -> Vec<Pending> {
        self.entries
    }
}

fn look_up(
    db: &Database,
    scope: &RefScope<'_>,
    target: &RefTarget,
    allowed: bool,
    hook: &RefHook,
) -> Result<Pending, StorageError> {
    Ok(match target {
        RefTarget::Artifact { .. } if !allowed => unavailable(RefUnavailableReason::Denied),
        RefTarget::Artifact { id } => {
            let wanted = RefTargetKey::Artifact {
                artifact_id: id.clone(),
            };
            match db.ref_target(scope.owner, &wanted)? {
                Ok(RefTargetFacts::Artifact { owner, indexed }) => {
                    admit_artifact(scope, &owner, indexed, id)
                }
                _ => unavailable(RefUnavailableReason::NotFound),
            }
        }
        RefTarget::PullRequest { key } => pull_request(db, scope, key, None, hook)?,
        RefTarget::DirectPullRequest { key, link_id } => {
            pull_request(db, scope, key, Some(*link_id), hook)?
        }
        RefTarget::LaneReport { lane_id, seq } => question::named_target(
            db,
            scope.owner,
            &RefTargetKey::LaneReport {
                lane_id: lane_id.clone(),
                seq: *seq,
            },
        )?,
        RefTarget::PlanTask { task_id } => question::named_target(
            db,
            scope.owner,
            &RefTargetKey::PlanTask {
                task_id: task_id.clone(),
            },
        )?,
        RefTarget::Reminder { id } => {
            question::named_target(db, scope.owner, &RefTargetKey::Reminder { id: id.clone() })?
        }
        RefTarget::Run { run_id } => question::named_target(
            db,
            scope.owner,
            &RefTargetKey::Run {
                run_id: run_id.clone(),
            },
        )?,
    })
}

/// The owner's active link to `key`; with `pin`, only that link.
fn pull_request(
    db: &Database,
    scope: &RefScope<'_>,
    key: &PullRequestKey,
    pin: Option<u64>,
    hook: &RefHook,
) -> Result<Pending, StorageError> {
    let wanted = RefTargetKey::PullRequest { key: key.clone() };
    Ok(match db.ref_target(scope.owner, &wanted)? {
        Ok(RefTargetFacts::PullRequest { link }) => {
            if pin.is_some_and(|pinned| pinned != link.link_id) {
                return Ok(unavailable(RefUnavailableReason::Unlinked));
            }
            run_hook(hook, RefHookPoint::AfterLinkRead);
            let snapshot = db.pull_request_snapshot(key)?;
            let card = card(&link, snapshot.as_ref());
            if card.validate().is_ok() {
                Pending::Done(RefResolution::PullRequest { card })
            } else {
                tracing::warn!("a stored pull request cannot be shown");
                unavailable(RefUnavailableReason::Unreadable)
            }
        }
        Err(RefTargetMiss::NotLinked) => unavailable(RefUnavailableReason::Unlinked),
        _ => unavailable(RefUnavailableReason::NotFound),
    })
}

fn admit_artifact(
    scope: &RefScope<'_>,
    owner: &storage::threads::ThreadRow,
    indexed: storage::artifact_refs::ArtifactRef,
    id: &str,
) -> Pending {
    let project = owner
        .project_id
        .as_deref()
        .and_then(|project| ProjectId::new(project).ok())
        .filter(|project| thread_matches((scope.root_of)(project).as_deref(), project, owner));
    let Some(project) = project else {
        return unavailable(RefUnavailableReason::NotFound);
    };
    let reference = ThreadId::new(scope.owner)
        .ok()
        .map(|thread| ArtifactRef {
            project,
            thread,
            artifact_id: id.to_owned(),
            digest: indexed.sha256.clone(),
        })
        .filter(|reference| reference.validate().is_ok());
    match reference {
        Some(reference) => Pending::Artifact { reference, indexed },
        None => unavailable(RefUnavailableReason::Unverified),
    }
}

/// A title or branch name within the wire's bound.
fn label(value: &str) -> String {
    if value.len() <= MAX_REF_LABEL_BYTES {
        return value.to_owned();
    }
    format!("{}…", text(value, MAX_REF_LABEL_BYTES - '…'.len_utf8()))
}

/// What is stored about the linked pull request; nothing for what was never fetched.
fn card(link: &PullRequestLink, snapshot: Option<&PullRequestSnapshot>) -> PullRequestCardView {
    let facts = snapshot.and_then(|snapshot| snapshot.facts.as_ref());
    PullRequestCardView {
        pull_request: reference(&link.key),
        link_revision: Revision(link.link_revision),
        title: snapshot
            .and_then(|snapshot| snapshot.display.title.as_ref())
            .map(|title| label(title.as_str())),
        head_branch: facts.map(|facts| label(&facts.head_branch)),
        base_branch: facts.map(|facts| label(&facts.base_branch)),
        state: facts.map(|facts| state_view(facts.state)),
        review: facts.map(|facts| review_view(facts.review_decision)),
        checks: facts
            .filter(|facts| facts.state == PullRequestState::Open)
            .map(|facts| verdict_view(&facts.checks, facts.checks_complete)),
        fetch_failed: snapshot
            .and_then(|snapshot| snapshot.last_attempt.as_ref())
            .is_some_and(|attempt| attempt.failure.is_some()),
        // From the same snapshot as the rest of the card, so a stored value that cannot be
        // read is said on the chip itself.
        diff_totals: snapshot
            .and_then(|snapshot| snapshot.display.diff_totals.as_ref())
            .map(diff_totals_view),
    }
}

/// One report's references between the two phases.
pub(crate) struct ReportRefs {
    refs: Vec<(LaneReportRefView, Option<usize>)>,
    pub(crate) unreadable: u32,
}

impl ReportRefs {
    /// The references with what their entries resolved to.
    pub(crate) fn resolved(self, resolutions: &[RefResolution]) -> Vec<ReportRefView> {
        self.refs
            .into_iter()
            .map(|(claim, entry)| ReportRefView {
                claim,
                resolution: entry.map(|entry| resolutions[entry].clone()),
            })
            .collect()
    }
}

/// Whether the stored claim can be sent as it was written. A typed identifier that the display
/// cut changed must not be looked up: what is left of it can name something else.
fn wireable(stored: &LaneReportArtifactRef, shown: &LaneReportRefView) -> bool {
    let cut = match (stored, shown) {
        (
            LaneReportArtifactRef::Typed(LaneArtifactRef::Artifact { id }),
            LaneReportRefView::Artifact { id: shown },
        ) => id != shown,
        (
            LaneReportArtifactRef::Typed(LaneArtifactRef::PullRequest { repo, .. }),
            LaneReportRefView::PullRequest { repo: shown, .. },
        ) => repo != shown,
        _ => false,
    };
    !cut && shown.check().is_ok()
}

/// Phase 1 of one request.
pub(crate) struct RefRead<'a> {
    pub collector: Collector,
    /// Whether the caller may read artifact metadata.
    pub allowed: bool,
    pub root_of: &'a dyn Fn(&ProjectId) -> Option<PathBuf>,
    pub hook: &'a RefHook,
}

impl RefRead<'_> {
    /// The references of a report that thread `owner` made. Only the first
    /// [`MAX_LANE_REPORT_REFS`] stored claims are read, before any of them is judged.
    pub(crate) fn report(
        &mut self,
        db: &Database,
        owner: &str,
        claims: &[LaneReportArtifactRef],
    ) -> Result<ReportRefs, StorageError> {
        let scope = RefScope {
            owner,
            root_of: self.root_of,
        };
        let mut read = ReportRefs {
            refs: Vec::new(),
            unreadable: 0,
        };
        for stored in claims.iter().take(MAX_LANE_REPORT_REFS) {
            let claim = report_ref_view(stored);
            if !wireable(stored, &claim) {
                tracing::warn!("a stored report reference cannot be shown as written");
                read.unreadable += 1;
                continue;
            }
            let target = match &claim {
                LaneReportRefView::Artifact { id } => {
                    Some(Ok(RefTarget::Artifact { id: id.clone() }))
                }
                LaneReportRefView::PullRequest { repo, number } => Some(
                    PullRequestKey::github(repo, *number).map(|key| RefTarget::PullRequest { key }),
                ),
                LaneReportRefView::Path { .. }
                | LaneReportRefView::Url { .. }
                | LaneReportRefView::Text { .. } => None,
            };
            let entry = match target {
                Some(Ok(target)) => {
                    Some(
                        self.collector
                            .collect(db, &scope, &target, self.allowed, self.hook)?,
                    )
                }
                // Not a pull request GitHub could have: nothing to look up.
                Some(Err(_)) => Some(
                    self.collector
                        .push(unavailable(RefUnavailableReason::NotFound)),
                ),
                None => None,
            };
            read.refs.push((claim, entry));
        }
        Ok(read)
    }
}

/// What phase 2 needs; it has no database and no runtime.
pub(crate) struct ArtifactVerifier {
    pub store: Option<Arc<ArtifactStore>>,
    pub hook: RefHook,
}

/// Finishes each entry exactly once, in order.
pub(crate) fn finish_all(
    entries: Vec<Pending>,
    verifier: &ArtifactVerifier,
) -> Result<Vec<RefResolution>, WorkbenchError> {
    entries
        .into_iter()
        .map(|entry| match entry {
            Pending::Done(resolution) => Ok(resolution),
            Pending::Artifact { reference, indexed } => {
                let store = verifier.store.as_ref().ok_or_else(storage_error)?;
                let checked = check_record(store, &reference, &indexed, || {
                    run_hook(&verifier.hook, RefHookPoint::BeforeLoad);
                });
                Ok(match checked {
                    Ok(record) => RefResolution::Artifact {
                        metadata: metadata(reference, &record),
                    },
                    Err(_) => RefResolution::Unavailable {
                        reason: RefUnavailableReason::Unverified,
                    },
                })
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
