//! What a question group itself refers to. Every target is checked again at each read: a stored
//! reference says where to look and permits nothing.
use storage::question_refs::{QuestionRefOrigin, QuestionRefTarget};
use workbench_protocol::ids::RunId;
use workbench_protocol::limits::MAX_TITLE_BYTES;
use workbench_protocol::namespaces::execution::plan::PlanTaskStatus;
use workbench_protocol::wire::{Sequence, UnixMillis};
use workbench_protocol::{QuestionRefClaim, QuestionRefView};

use super::*;
use crate::areas::lanes::report_status;
use crate::queries::protected_text;

/// One group's references between the two phases.
#[derive(Default)]
pub(crate) struct QuestionRefs {
    refs: Vec<(
        QuestionRefClaim,
        workbench_protocol::QuestionRefOrigin,
        usize,
    )>,
    pub(crate) unreadable: u32,
}

impl QuestionRefs {
    /// The references with what their entries resolved to. A resolution the wire cannot carry
    /// makes only its own reference unreadable.
    pub(crate) fn resolved(self, resolutions: &[RefResolution]) -> Vec<QuestionRefView> {
        self.refs
            .into_iter()
            .map(|(claim, origin, entry)| {
                let mut view = QuestionRefView {
                    claim,
                    origin,
                    resolution: resolutions[entry].clone(),
                };
                if view.validate().is_err() {
                    tracing::warn!("a resolved question reference cannot be shown");
                    view.resolution = RefResolution::Unavailable {
                        reason: RefUnavailableReason::Unreadable,
                    };
                }
                view
            })
            .collect()
    }
}

impl RefRead<'_> {
    /// The references stored with `group_id`, asked by the conversation `asking`.
    pub(crate) fn question_refs(
        &mut self,
        db: &Database,
        asking: &str,
        group_id: &str,
    ) -> Result<QuestionRefs, StorageError> {
        let stored = db.question_group_refs(group_id)?;
        if stored.beyond {
            tracing::warn!("a question group names more references than are read");
        }
        let mut read = QuestionRefs {
            refs: Vec::new(),
            unreadable: u32::try_from(stored.skipped).unwrap_or(u32::MAX),
        };
        for reference in stored.refs {
            let Some(claim) = claim(&reference.target).filter(|claim| claim.check().is_ok()) else {
                tracing::warn!("a stored question reference cannot be shown");
                read.unreadable += 1;
                continue;
            };
            let entry = match reference.target {
                QuestionRefTarget::Artifact { id, owner_thread } => {
                    self.question_artifact(db, asking, &owner_thread, id)?
                }
                QuestionRefTarget::PullRequest {
                    repo,
                    number,
                    link_id,
                } => match PullRequestKey::github(&repo, number) {
                    Ok(key) => {
                        self.asked(db, asking, &RefTarget::DirectPullRequest { key, link_id })?
                    }
                    Err(_) => {
                        read.unreadable += 1;
                        continue;
                    }
                },
                QuestionRefTarget::LaneReport { lane_id, seq } => {
                    self.asked(db, asking, &RefTarget::LaneReport { lane_id, seq })?
                }
                QuestionRefTarget::PlanTask { task_id } => {
                    self.asked(db, asking, &RefTarget::PlanTask { task_id })?
                }
                QuestionRefTarget::Run { run_id } => {
                    self.asked(db, asking, &RefTarget::Run { run_id })?
                }
            };
            let origin = match reference.origin {
                QuestionRefOrigin::Lead => workbench_protocol::QuestionRefOrigin::Lead,
            };
            read.refs.push((claim, origin, entry));
        }
        Ok(read)
    }

    /// A target that the thread `owner` answers for.
    fn asked(
        &mut self,
        db: &Database,
        owner: &str,
        target: &RefTarget,
    ) -> Result<usize, StorageError> {
        let scope = RefScope {
            owner,
            root_of: self.root_of,
        };
        self.collector
            .collect(db, &scope, target, self.allowed, self.hook)
    }

    /// An artifact of the thread that held it when the question was asked, if that thread is
    /// still within what `asking` may refer to. A caller that may not read artifacts is refused
    /// before anything about it is looked up.
    fn question_artifact(
        &mut self,
        db: &Database,
        asking: &str,
        owner: &str,
        id: String,
    ) -> Result<usize, StorageError> {
        if !self.allowed {
            return Ok(self
                .collector
                .push(unavailable(RefUnavailableReason::Denied)));
        }
        run_hook(self.hook, RefHookPoint::ScopeLookup);
        let refused = match db.ref_in_scope(asking, owner) {
            Ok(true) => return self.asked(db, owner, &RefTarget::Artifact { id }),
            Ok(false) => RefUnavailableReason::NotFound,
            Err(error) if error.is_data_decode_error() => {
                tracing::warn!("the scope of a question reference cannot be read");
                RefUnavailableReason::Unreadable
            }
            Err(error) => return Err(error),
        };
        Ok(self.collector.push(unavailable(refused)))
    }
}

/// The stored target as it is told; `None` when the wire has no form for it.
fn claim(target: &QuestionRefTarget) -> Option<QuestionRefClaim> {
    Some(match target {
        QuestionRefTarget::LaneReport { lane_id, seq } => QuestionRefClaim::LaneReport {
            lane_id: lane_id.clone(),
            seq: Sequence(*seq),
        },
        QuestionRefTarget::Artifact { id, .. } => QuestionRefClaim::Artifact { id: id.clone() },
        QuestionRefTarget::PullRequest { repo, number, .. } => QuestionRefClaim::PullRequest {
            repo: repo.clone(),
            number: *number,
        },
        QuestionRefTarget::PlanTask { task_id } => QuestionRefClaim::PlanTask {
            task_id: task_id.clone(),
        },
        QuestionRefTarget::Run { run_id } => QuestionRefClaim::Run {
            run: RunId::new(run_id.as_str()).ok()?,
        },
    })
}

/// A report, plan task or run that `owner` may refer to.
pub(super) fn named_target(
    db: &Database,
    owner: &str,
    wanted: &RefTargetKey,
) -> Result<Pending, StorageError> {
    let thread_of = |thread: String| ThreadId::new(thread).ok();
    Ok(match db.ref_target(owner, wanted)? {
        Ok(RefTargetFacts::LaneReport {
            lane_thread_id,
            report,
        }) => match thread_of(lane_thread_id) {
            Some(lane_thread) => Pending::Done(RefResolution::LaneReport {
                lane_thread,
                status: report_status(report.status),
                summary: protected_text(&report.summary, MAX_TITLE_BYTES),
                created_at: UnixMillis((report.created_at_ns.max(0) / 1_000_000) as u64),
            }),
            None => unavailable(RefUnavailableReason::Unreadable),
        },
        Ok(RefTargetFacts::PlanTask { title, status }) => Pending::Done(RefResolution::PlanTask {
            title: label(&title),
            status: status.map(plan_status),
        }),
        Ok(RefTargetFacts::Run { thread_id }) => match thread_of(thread_id) {
            Some(thread) => Pending::Done(RefResolution::Run { thread }),
            None => unavailable(RefUnavailableReason::Unreadable),
        },
        _ => unavailable(RefUnavailableReason::NotFound),
    })
}

fn plan_status(status: event_bus::PlanTaskStatus) -> PlanTaskStatus {
    match status {
        event_bus::PlanTaskStatus::Pending => PlanTaskStatus::Pending,
        event_bus::PlanTaskStatus::InProgress => PlanTaskStatus::InProgress,
        event_bus::PlanTaskStatus::Completed => PlanTaskStatus::Completed,
        event_bus::PlanTaskStatus::Blocked => PlanTaskStatus::Blocked,
        event_bus::PlanTaskStatus::Interrupted => PlanTaskStatus::Interrupted,
    }
}
