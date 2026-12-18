//! A thread's own sandbox review setting: the wire and runtime forms of what the sidebar
//! stores, how a new thread gets its first value, and the host's side of the runtime's
//! lane port.
//!
//! The sidebar owns the stored value. A new thread copies it once, at creation, from the
//! project's default (an ordinary thread) or from the thread it was made from (a fork or a
//! lane); after that the copy is independent. The runtime's live value is changed only
//! while the sidebar lock that saved the new value is still held.
use super::*;
use config::EscalationApproval;
use workbench_protocol::namespaces::settings::{SandboxEscalationFeature, SandboxEscalationMode};
use workspace_state::{ReviewMode, ReviewOrigin, ReviewValue, ThreadReview};

/// The attempts and the pause of the bounded wait for the sidebar lock. The lock is held
/// for an instant by any other writer; the same bound as the title writer's.
const LOCK_ATTEMPTS: u32 = 20;
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

pub(super) fn value_from_wire(value: SandboxEscalationFeature) -> ReviewValue {
    ReviewValue {
        mode: match value.mode {
            SandboxEscalationMode::Auto => ReviewMode::Auto,
            SandboxEscalationMode::User => ReviewMode::User,
            SandboxEscalationMode::Off => ReviewMode::Off,
            SandboxEscalationMode::Yolo => ReviewMode::Yolo,
        },
        escalate_to_user_on_deny: value.escalate_to_user_on_deny,
    }
}

pub(super) fn value_to_wire(value: ReviewValue) -> SandboxEscalationFeature {
    SandboxEscalationFeature {
        mode: match value.mode {
            ReviewMode::Auto => SandboxEscalationMode::Auto,
            ReviewMode::User => SandboxEscalationMode::User,
            ReviewMode::Off => SandboxEscalationMode::Off,
            ReviewMode::Yolo => SandboxEscalationMode::Yolo,
        },
        escalate_to_user_on_deny: value.escalate_to_user_on_deny,
    }
}

/// The pair the runtime judges by.
pub(crate) fn pair_of(value: ReviewValue) -> (EscalationApproval, bool) {
    (
        match value.mode {
            ReviewMode::Auto => EscalationApproval::Auto,
            ReviewMode::User => EscalationApproval::User,
            ReviewMode::Off => EscalationApproval::Off,
            ReviewMode::Yolo => EscalationApproval::Yolo,
        },
        value.escalate_to_user_on_deny,
    )
}

pub(super) fn review_to_wire(review: ThreadReview) -> ThreadSandboxReview {
    ThreadSandboxReview {
        value: value_to_wire(review.value),
        origin: match review.origin {
            ReviewOrigin::Explicit => ThreadReviewOrigin::Explicit,
            ReviewOrigin::Inherited => ThreadReviewOrigin::Inherited,
        },
    }
}

pub(super) const fn inherited(value: ReviewValue) -> ThreadReview {
    ThreadReview {
        value,
        origin: ReviewOrigin::Inherited,
    }
}

pub(super) const fn explicit(value: ReviewValue) -> ThreadReview {
    ThreadReview {
        value,
        origin: ReviewOrigin::Explicit,
    }
}

/// The copy a thread made from another thread starts with: that thread's own setting, or
/// none. The copy is marked inherited whatever the source's origin was.
pub(super) fn copy_of(source: &ThreadRecord) -> Option<ThreadReview> {
    source.sandbox_review.map(|review| inherited(review.value))
}

/// What a creation asked of the new thread's review setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewCreation {
    /// Nobody said anything: the project's default at the time of creation.
    ProjectDefault,
    /// The person left the shield alone; the client showed this default (`None`: none).
    Expect(Option<ReviewValue>),
    /// The person chose this setting.
    Set(ReviewValue),
    /// The person chose to follow the global setting.
    Reset,
}

impl ReviewCreation {
    pub(crate) fn from_wire(wire: Option<&NewThreadReview>) -> Self {
        match wire {
            None => Self::ProjectDefault,
            Some(NewThreadReview::Inherit { expected_default }) => {
                Self::Expect((*expected_default).map(value_from_wire))
            }
            Some(NewThreadReview::Set { value }) => Self::Set(value_from_wire(*value)),
            Some(NewThreadReview::Reset) => Self::Reset,
        }
    }

    /// Whether the request carries a statement of the client (and is compared with what a
    /// reservation already saved) rather than leaving everything to the host.
    pub(crate) fn is_stated(&self) -> bool {
        !matches!(self, Self::ProjectDefault)
    }

    /// The setting a thread created now from the project's default has under this request:
    /// what the saved record of an already reserved thread must equal.
    pub(super) fn intended(&self) -> Option<ThreadReview> {
        match self {
            Self::ProjectDefault | Self::Reset | Self::Expect(None) => None,
            Self::Expect(Some(value)) => Some(inherited(*value)),
            Self::Set(value) => Some(explicit(*value)),
        }
    }
}

/// Where a new thread's setting is copied from when no person chose one.
pub(super) enum ReviewSource<'a> {
    /// An ordinary thread: the project's default.
    Project,
    /// A fork or a lane: the thread it was made from, which may have no record.
    Thread(&'a ThreadId),
    /// A fork whose source thread could not be resolved: nothing to copy.
    Detached,
}

/// Why a creation was refused.
#[derive(Debug)]
pub(super) enum CreateError {
    /// The project's default is not the one the client showed.
    DefaultChanged,
    /// The thread exists and is not a reservation this request can be a retry of.
    Conflict,
    /// Another writer kept the sidebar lock past the bounded wait; the same request may be sent again.
    Busy,
    Other(String),
}

impl From<String> for CreateError {
    fn from(reason: String) -> Self {
        Self::Other(reason)
    }
}

impl CreateError {
    pub(super) fn into_wire(self) -> WorkbenchError {
        match self {
            Self::DefaultChanged => WorkbenchError::new_thread_review_default_changed(),
            Self::Conflict => WorkbenchError::new(
                ErrorCode::Conflict,
                "the conversation already exists with another review setting",
                RetryAdvice::AfterResync,
            ),
            Self::Busy => WorkbenchError::new(
                ErrorCode::Busy,
                "the shared sidebar is being saved; send again",
                RetryAdvice::SameRequest,
            ),
            Self::Other(reason) => internal(&reason),
        }
    }
}

/// The project's current default, or `None` for an unknown project.
pub(super) fn project_default(
    sidebar: &workspace_state::SidebarState,
    project: &workspace_state::ProjectId,
) -> Option<Option<ReviewValue>> {
    sidebar
        .projects
        .iter()
        .find(|p| &p.id == project)
        .map(|p| p.next_thread_sandbox_review)
}

/// The setting a thread being created now starts with, and the project default the creation
/// leaves behind. `Err` when nothing may be created. Nothing is stored here.
pub(super) fn first_value(
    sidebar: &workspace_state::SidebarState,
    project: &workspace_state::ProjectId,
    creation: &ReviewCreation,
    source: &ReviewSource<'_>,
) -> Result<(Option<ThreadReview>, Option<Option<ReviewValue>>), CreateError> {
    match creation {
        ReviewCreation::Set(value) => return Ok((Some(explicit(*value)), Some(Some(*value)))),
        ReviewCreation::Reset => return Ok((None, Some(None))),
        ReviewCreation::ProjectDefault | ReviewCreation::Expect(_) => {}
    }
    match source {
        ReviewSource::Detached => Ok((None, None)),
        ReviewSource::Thread(origin) => Ok((
            sidebar
                .threads
                .iter()
                .find(|t| &t.id == *origin)
                .and_then(copy_of),
            None,
        )),
        ReviewSource::Project => {
            let current = project_default(sidebar, project).flatten();
            if let ReviewCreation::Expect(shown) = creation
                && *shown != current
            {
                return Err(CreateError::DefaultChanged);
            }
            Ok((current.map(inherited), None))
        }
    }
}

impl Service {
    /// Puts the value just saved for `thread` into the runtime. Called while the sidebar lock that
    /// saved it is still held, so two writers cannot reach the runtime in the other order.
    pub(super) fn apply_review_live(&self, thread: &ThreadId, review: Option<ThreadReview>) {
        if let Some(runtime) = &self.runtime {
            runtime.set_thread_sandbox_review(
                &thread.to_string(),
                review.map(|review| pair_of(review.value)),
            );
        }
    }

    /// Declares every saved thread's own setting to the runtime. Only a core's start does this:
    /// the commands that follow change one thread each and update the runtime themselves.
    pub(super) fn declare_review(&self, document: &SidebarDocument) {
        for thread in &document.sidebar.threads {
            self.apply_review_live(&thread.id, thread.sandbox_review);
        }
    }

    /// The sidebar lock, tried a bounded number of times: another writer holds it for an instant.
    /// The pause is a wait on a file lock, which cannot signal its release.
    fn lock_bounded(&self) -> Result<workspace_state::SidebarLock, String> {
        self.lock_retrying().map_err(|error| match error {
            StoreError::Busy => "the shared sidebar stayed busy; try again".into(),
            error => error.to_string(),
        })
    }

    /// The bounded wait of [`Self::lock_bounded`], with the lock's own error kept: still
    /// [`StoreError::Busy`] once the bound is spent, so a caller can tell it from a real failure.
    pub(super) fn lock_retrying(&self) -> Result<workspace_state::SidebarLock, StoreError> {
        let mut attempts = 0;
        loop {
            match self.store.lock() {
                Err(StoreError::Busy) if attempts + 1 < LOCK_ATTEMPTS => {
                    attempts += 1;
                    std::thread::sleep(LOCK_RETRY);
                }
                result => return result,
            }
        }
    }

    /// Settles a lane that is about to run for the first time: the copy of its creator's setting
    /// is saved with the lane's first record and put into the runtime before the lane starts.
    /// A lane the sidebar already lists keeps its saved value. A lane that cannot be listed (its
    /// project is not in the sidebar) starts under the global setting only when the thread it was
    /// made from has no setting of its own; an unreadable sidebar proves nothing and refuses.
    pub(super) fn settle_lane(&self, lane_thread: &str, origin_thread: &str) -> Result<(), String> {
        let id = ThreadId::new(lane_thread);
        let origin = ThreadId::new(origin_thread);
        let deleted = (self.tombstones)()?;
        let lock = self.lock_bounded()?;
        let mut document = self.store.read(&lock).map_err(|e| e.to_string())?;
        document.prune_threads(&*deleted);
        let before = document.clone();
        // The lane gets its first record now only when there is a setting to copy. Without one
        // the lane stays unlisted until a client lists it, as before, and starts under the global
        // setting: nothing can give its creator a setting in between, because every command
        // lists the pending lanes (with the creator's value of that moment) before it applies.
        let creator_pinned = document
            .sidebar
            .threads
            .iter()
            .any(|t| t.id == origin && t.sandbox_review.is_some());
        let snapshot = if creator_pinned {
            self.repair_membership(&mut document.sidebar)?
        } else {
            None
        };
        let wrote = document != before;
        if wrote {
            self.store
                .write(&lock, &document)
                .map_err(|e| e.to_string())?;
            self.project_saved(&lock, &mut document, snapshot);
        }
        let listed = document.sidebar.threads.iter().find(|t| t.id == id);
        let review = match listed {
            Some(record) => record.sandbox_review,
            None => {
                let origin_review = document
                    .sidebar
                    .threads
                    .iter()
                    .find(|t| t.id == origin)
                    .and_then(|t| t.sandbox_review);
                if origin_review.is_some() {
                    return Err(format!(
                        "lane {lane_thread} cannot be listed in the sidebar, so the setting of {origin_thread} cannot be copied to it"
                    ));
                }
                None
            }
        };
        self.apply_review_live(&id, review);
        drop(lock);
        if wrote {
            self.publish();
        }
        Ok(())
    }
}

/// The runtime's port to the lane settlement. It holds the service weakly: the service owns the
/// runtime.
pub(super) struct HostLaneReview {
    service: std::sync::Weak<Service>,
}

impl HostLaneReview {
    pub(super) fn new(service: &Arc<Service>) -> Self {
        Self {
            service: Arc::downgrade(service),
        }
    }
}

impl runtime::lanes::LaneReviewAuthority for HostLaneReview {
    fn settle(&self, lane_thread: &str, origin_thread: &str) -> Result<(), String> {
        let service = self
            .service
            .upgrade()
            .ok_or_else(|| "the workspace service is gone".to_owned())?;
        service.settle_lane(lane_thread, origin_thread)
    }
}

impl WorkspaceArea {
    /// The default the next ordinary new thread of `project` starts with.
    pub(super) fn new_thread_defaults(
        document: &SidebarDocument,
        project: &WireProject,
    ) -> Result<NewThreadDefaults, WorkbenchError> {
        let id = workspace_state::ProjectId::new(project.as_str());
        // A project the sidebar does not list yet (the core's own project, before its first
        // thread) has no default; its first thread is created with none, as the creation does.
        let default = project_default(&document.sidebar, &id).flatten();
        Ok(NewThreadDefaults {
            project: project.clone(),
            sandbox_review: default.map(value_to_wire),
        })
    }
}
