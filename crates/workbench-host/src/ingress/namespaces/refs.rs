//! The reads that resolve references: `GetLane` and `GetQuestionGroupContext`. They read
//! artifact files, so a transport prepares them under the host lock, releases it and runs them.
use std::path::PathBuf;

use workbench_protocol::RefResolution;
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::{ErrorCode, WorkbenchError};
use workbench_protocol::ids::ProjectId;
use workbench_protocol::namespaces::lanes::{LaneDetail, LaneReportRefView};
use workbench_protocol::namespaces::{LanesQuery, LanesReply, QuestionsQuery, QuestionsReply};
use workbench_protocol::queries::{Query, QueryReply};
use workbench_protocol::views::QuestionGroupContextView;

use super::artifacts::metadata_surface;
use crate::ingress::CommandHost;
use crate::queries::error;
use crate::refs::{
    ArtifactVerifier, Collector, Pending, QuestionRefs, RefHookPoint, RefRead, ReportRefs,
    finish_all, run_hook,
};

/// A reference read after phase 1: everything the database says, and the files still to check.
pub struct RefQueryJob {
    view: PendingView,
    entries: Vec<Pending>,
    verifier: ArtifactVerifier,
}

enum PendingView {
    Lane {
        detail: Box<LaneDetail>,
        refs: Option<ReportRefs>,
    },
    Context {
        view: QuestionGroupContextView,
        refs: Vec<ReportRefs>,
        group: QuestionRefs,
    },
}

impl CommandHost {
    /// `Some` for a read that resolves references: prepare it here, release the host
    /// lock, then [`RefQueryJob::run`] it. `provenance` is the transport's.
    pub fn prepare_ref_query(
        &self,
        query: &Query,
        provenance: &Provenance,
    ) -> Option<Result<RefQueryJob, WorkbenchError>> {
        match query {
            Query::Lanes(LanesQuery::GetLane { lane_id }) => {
                Some(self.prepare_refs(provenance, |request| {
                    let (detail, refs) = self.areas.lanes.detail_parts(lane_id, request)?;
                    Ok(PendingView::Lane {
                        detail: Box::new(detail),
                        refs,
                    })
                }))
            }
            Query::Questions(QuestionsQuery::GetQuestionGroupContext(context)) => {
                Some(self.prepare_refs(provenance, |request| {
                    let (view, refs, group) = self
                        .projection
                        .question_group_context_parts(context, request)?;
                    Ok(PendingView::Context { view, refs, group })
                }))
            }
            _ => None,
        }
    }

    fn prepare_refs(
        &self,
        provenance: &Provenance,
        read: impl FnOnce(&mut RefRead<'_>) -> Result<PendingView, WorkbenchError>,
    ) -> Result<RefQueryJob, WorkbenchError> {
        provenance.validate()?;
        let root_of = |project: &ProjectId| -> Option<PathBuf> { self.projects.root_of(project) };
        let mut request = RefRead {
            collector: Collector::default(),
            allowed: metadata_surface(provenance).is_ok(),
            root_of: &root_of,
            hook: &self.ref_hook,
        };
        let view = read(&mut request)?;
        Ok(RefQueryJob {
            view,
            entries: request.collector.into_entries(),
            verifier: ArtifactVerifier {
                store: self.areas.artifacts.store.clone(),
                hook: self.ref_hook.clone(),
            },
        })
    }
}

impl RefQueryJob {
    /// Checks the artifact files and builds the reply. Blocking file I/O, no host lock.
    ///
    /// # Errors
    /// No artifact store is wired although an artifact has to be checked, or the reply does not
    /// fit the protocol.
    pub fn run(self) -> Result<QueryReply, WorkbenchError> {
        run_hook(&self.verifier.hook, RefHookPoint::BetweenPhases);
        let resolutions = finish_all(self.entries, &self.verifier)?;
        let (reply, checked) = match self.view {
            PendingView::Lane { mut detail, refs } => {
                if let (Some(report), Some(refs)) = (detail.latest_report.as_mut(), refs) {
                    report.unreadable_refs = refs.unreadable;
                    report.artifact_refs = resolved(refs, &resolutions);
                }
                let checked = detail.validate();
                (QueryReply::Lanes(LanesReply::Lane(detail)), checked)
            }
            PendingView::Context {
                mut view,
                refs,
                group,
            } => {
                for (report, refs) in view.reports.iter_mut().zip(refs) {
                    report.unreadable_refs = refs.unreadable;
                    report.refs = resolved(refs, &resolutions);
                }
                view.unreadable_refs = group.unreadable;
                view.wake = group.wake;
                view.refs = group.resolved(&resolutions);
                let checked = view.validate();
                (
                    QueryReply::Questions(QuestionsReply::GroupContext(view)),
                    checked,
                )
            }
        };
        if let Err(invalid) = checked {
            tracing::error!(?invalid, "a reference read built an invalid reply");
            return Err(error(ErrorCode::Internal, "the reply could not be built"));
        }
        Ok(reply)
    }
}

fn resolved(
    refs: ReportRefs,
    resolutions: &[RefResolution],
) -> Vec<workbench_protocol::ReportRefView> {
    let refs = refs.resolved(resolutions);
    debug_assert!(refs.iter().all(|reference| {
        reference.resolution.is_some()
            == matches!(
                reference.claim,
                LaneReportRefView::Artifact { .. } | LaneReportRefView::PullRequest { .. }
            )
    }));
    refs
}
