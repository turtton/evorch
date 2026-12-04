//! A person asks for the lessons in use to be reviewed.
//!
//! It runs the same learning job as every other pass, with the same independent review and
//! the same publication; what differs is the evidence. There is no conversation: the job's
//! snapshot holds only the lessons themselves, so a candidate can rest only on what those
//! lessons say to each other. It works whether or not `auto_on_boundaries` is on.

use std::path::PathBuf;
use std::sync::Arc;

use crate::AgentRuntime;
use crate::learning::{FileSelection, SourceSnapshot};
use crate::learning_jobs::{AdmitRequest, LearningAdmission};

const MANUAL_PROMPT: &str = "Manual review of the lessons in use. There is no conversation: \
compare the lessons with each other and propose a change only where they duplicate or \
contradict one another.";

const MANUAL_FILES_PROMPT: &str = "Manual review of the lessons and instruction files in use. There is no conversation: compare them with each other and propose a change only where they duplicate or contradict one another.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualSkip {
    /// Self improvement or lesson collection is off.
    Disabled,
    /// No learning route is configured.
    NoRoute,
    /// The project has no promoted, non-harness lesson to review.
    NoLessons,
    /// Nothing the request chose can be reviewed: no such lessons, no readable file.
    NothingToReview,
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

/// What a person asks to have reviewed.
#[derive(Debug, Clone, Default)]
pub struct ManualReviewRequest {
    /// The project's canonical root: where its files are read from and which lessons are its.
    /// `None` reviews the startup project's lessons only.
    pub project_root: Option<PathBuf>,
    pub memory: bool,
    pub files: FileSelection,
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
        let Some(mut learning) = self.shared.learning.get().cloned() else {
            return Skipped(ManualSkip::NoRoute);
        };
        if let Some(project) = project {
            learning.project = project.to_owned();
        }
        let Some(scope) = self.capture_subtraction_scope(&learning.project, true) else {
            return Skipped(ManualSkip::NoLessons);
        };
        self.admit_manual(request_key, learning, Some(scope), None)
    }

    /// Starts a manual review of what `request` chose. It has no conversation and is not held
    /// back by an open or closed proposal: a person asked.
    pub fn request_manual_review(
        &self,
        request_key: &str,
        request: ManualReviewRequest,
    ) -> ManualReviewOutcome {
        use ManualReviewOutcome::Skipped;
        let Some(settings) = self.shared.self_improvement.get() else {
            return Skipped(ManualSkip::Disabled);
        };
        if !settings.policy.collect_lessons {
            return Skipped(ManualSkip::Disabled);
        }
        let Some(mut learning) = self.shared.learning.get().cloned() else {
            return Skipped(ManualSkip::NoRoute);
        };
        if let Some(slug) = request
            .project_root
            .as_deref()
            .and_then(|root| self.shared.project_slug(root))
        {
            learning.project = slug;
        }
        let lessons = request
            .memory
            .then(|| self.capture_subtraction_scope(&learning.project, true))
            .flatten();
        let files = request.project_root.as_deref().and_then(|root| {
            self.capture_file_scope(root, &learning.project, &request.files, true)
        });
        if lessons.is_none() && files.is_none() {
            return Skipped(ManualSkip::NothingToReview);
        }
        self.admit_manual(request_key, learning, lessons, files)
    }

    fn admit_manual(
        &self,
        request_key: &str,
        learning: crate::memory_queue::LearningSettings,
        lessons: Option<crate::learning::SubtractionScope>,
        files: Option<crate::learning::FileScopeSnapshot>,
    ) -> ManualReviewOutcome {
        use ManualReviewOutcome::Skipped;
        let Some(settings) = self.shared.self_improvement.get() else {
            return Skipped(ManualSkip::Disabled);
        };
        let daily_limit = settings.policy.daily_limit;
        let Some(queue) = self.learning_job_queue() else {
            return Skipped(ManualSkip::NoRoute);
        };
        let prompt = if files.is_some() {
            MANUAL_FILES_PROMPT
        } else {
            MANUAL_PROMPT
        };
        let task_id = if files.is_some() {
            format!("manual-review:{request_key}")
        } else {
            format!("manual-lesson-review:{request_key}")
        };
        let mut snapshot = SourceSnapshot::empty();
        snapshot.subtraction = lessons;
        snapshot.files = files;
        let Ok(evidence_json) = snapshot.to_json() else {
            return Skipped(ManualSkip::Failed("evidence"));
        };
        // The job needs an id of the kind every job has as its source; nothing runs under it.
        let source = self.reserve_run_id();
        let admission = queue.admit(AdmitRequest {
            task_id: task_id.clone(),
            roots: Vec::new(),
            goal: false,
            boundary: true,
            daily_limit,
            project: learning.project.clone(),
            source_run_id: source.to_string(),
            prompt: prompt.to_owned(),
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
            prompt.to_owned(),
            task_id.clone(),
            Arc::new(snapshot),
            source,
        );
        ManualReviewOutcome::Admitted { task_id }
    }
}
