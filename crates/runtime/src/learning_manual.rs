//! A person asks for the lessons in use to be reviewed.
//!
//! It runs the same learning job as every other pass, with the same independent review and
//! the same publication; what differs is the evidence. There is no conversation: the job's
//! snapshot holds only the lessons themselves, so a candidate can rest only on what those
//! lessons say to each other. It works whether or not `auto_on_boundaries` is on.

use std::sync::Arc;

use crate::AgentRuntime;
use crate::learning::SourceSnapshot;
use crate::learning_jobs::{AdmitRequest, LearningAdmission};

const MANUAL_PROMPT: &str = "Manual review of the lessons in use. There is no conversation: \
compare the lessons with each other and propose a change only where they duplicate or \
contradict one another.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualSkip {
    /// Self improvement or lesson collection is off.
    Disabled,
    /// No learning route is configured.
    NoRoute,
    /// The project has no promoted, non-harness lesson to review.
    NoLessons,
    /// This request key was already accepted.
    Duplicate,
    /// The shared daily admission quota is spent.
    Quota,
    /// The job could not be started.
    Failed(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualReviewOutcome {
    Admitted { task_id: String },
    Skipped(ManualSkip),
}

impl AgentRuntime {
    /// Starts a manual review of `project`'s lessons (the startup project when `None`).
    /// Idempotent per `request_key`: a repeat is `Skipped(Duplicate)`. Returns once the job
    /// is admitted; its result is the lessons it publishes.
    pub fn request_manual_lesson_review(
        &self,
        request_key: &str,
        project: Option<&str>,
    ) -> ManualReviewOutcome {
        use ManualReviewOutcome::Skipped;
        let Some(settings) = self.shared.self_improvement.get() else {
            return Skipped(ManualSkip::Disabled);
        };
        if !settings.policy.collect_lessons {
            return Skipped(ManualSkip::Disabled);
        }
        let daily_limit = settings.policy.daily_limit;
        let Some(mut learning) = self.shared.learning.get().cloned() else {
            return Skipped(ManualSkip::NoRoute);
        };
        if let Some(project) = project {
            learning.project = project.to_owned();
        }
        let Some(queue) = self.learning_job_queue() else {
            return Skipped(ManualSkip::NoRoute);
        };
        let Some(scope) = self.capture_subtraction_scope(&learning.project, true) else {
            return Skipped(ManualSkip::NoLessons);
        };
        let mut snapshot = SourceSnapshot::empty();
        snapshot.subtraction = Some(scope);
        let Ok(evidence_json) = snapshot.to_json() else {
            return Skipped(ManualSkip::Failed("evidence"));
        };
        // The job needs an id of the kind every job has as its source; nothing runs under it.
        let source = self.reserve_run_id();
        let task_id = format!("manual-lesson-review:{request_key}");
        let admission = queue.admit(AdmitRequest {
            task_id: task_id.clone(),
            roots: Vec::new(),
            goal: false,
            boundary: true,
            daily_limit,
            project: learning.project.clone(),
            source_run_id: source.to_string(),
            prompt: MANUAL_PROMPT.to_owned(),
            evidence_json,
            progress: Vec::new(),
        });
        match admission {
            Ok(LearningAdmission::Admitted) => {}
            Ok(LearningAdmission::Duplicate | LearningAdmission::ProgressConflict) => {
                return Skipped(ManualSkip::Duplicate);
            }
            Ok(LearningAdmission::QuotaExhausted) => return Skipped(ManualSkip::Quota),
            Ok(LearningAdmission::Cancelled) => return Skipped(ManualSkip::Failed("cancelled")),
            Err(_) => return Skipped(ManualSkip::Failed("storage")),
        }
        self.shared
            .learning_jobs_changed
            .send_modify(|n| *n = n.wrapping_add(1));
        self.start_boundary_job(
            learning,
            MANUAL_PROMPT.to_owned(),
            task_id.clone(),
            Arc::new(snapshot),
            source,
        );
        ManualReviewOutcome::Admitted { task_id }
    }
}
