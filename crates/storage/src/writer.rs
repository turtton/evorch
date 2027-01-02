//! 専用スレッド上の単一 SQLite writer を管理します。

use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::JoinHandle;

use event_bus::{Event, UsageBucket, UsageSink};

use crate::db::{file_sizes, temp_files_bytes};
use crate::entity::SecretGuard;
use crate::{
    CatalogUpdateRecord, Database, DiagnosticCleanupScope, DiagnosticCleanupSummary,
    ReconcileSummary, StorageConfig, StorageError,
};

pub(crate) mod admin_audit;
mod admission;
mod cleanup;
mod cloud_ledger;
mod conversation_plan;
mod discord_candidates;
mod discord_deletes;
mod discord_notices;
mod discord_replies;
mod discord_roles;
mod federation;
mod federation_link;
mod file_proposals;
mod github_binding;
mod github_candidates;
mod github_comments;
mod github_notices;
mod index;
mod lane_control;
mod lane_delivery;
mod lane_instructions;
mod lane_management;
mod lanes;
mod learning_jobs;
mod pull_request_auto_fix;
mod pull_requests;
mod recovery;
mod reminders;
mod resume_intent;
mod thread_goal_usage;
use crate::thread_index::{
    IndexCapacityStatus, IndexLease, IndexOwner, IndexSettingsReceipt, IndexStepResult,
    LeaseResult, ReindexRequest, RequestFailure, RequestStatus, RequestSubmission,
    ThreadIndexSettings,
};
pub use index::{
    Registration, RegistrationProgress, THREAD_INDEX_LEASE_NS, ThreadIndexCounters,
    ThreadIndexJobStatus, WalWaitStatus,
};
#[cfg(test)]
mod manual_cleanup_tests;
mod state;
#[cfg(test)]
mod stream_tests;

use state::{StartState, log_size_state, log_temp_state, run_writer_with_index, temp_exceeded};

type ReplyTx<T = ()> = mpsc::Sender<Result<T, StorageError>>;
type SnapshotReplyTx<T = crate::thread_index::SnapshotReceipt> =
    mpsc::Sender<Result<T, crate::thread_index::SnapshotApiError>>;
type IntentReplyTx<T, E = StorageError> =
    mpsc::Sender<Result<T, crate::resume_intent::IntentCommitError<E>>>;
type ReconcileReplyTx = mpsc::Sender<Result<ReconcileSummary, StorageError>>;

// AgentRunStarted 追加で Event が大型化。Box 化は append hot path に alloc を
// 増やすためサイズを許容する。
#[allow(clippy::large_enum_variant)]
enum Command {
    History(crate::history::background::Write),
    ConversationPlan(
        crate::repo::conversation_plan::WriteRequest,
        ReplyTx<crate::conversation_plan::PlanApplied>,
    ),
    LaneLinked(
        Box<(
            crate::lanes::NewLane,
            crate::conversation_plan::LaneLinkRequest,
        )>,
        ReplyTx<crate::conversation_plan::LaneLinked>,
    ),
    AdvanceHandoff(
        crate::handoffs::HandoffTransition,
        ReplyTx<crate::handoffs::HandoffReceipt>,
    ),
    UpsertThreadGoalUsage(String, String, String, event_bus::ThreadGoalUsage, ReplyTx),
    Usage(Vec<UsageBucket>),
    RecordUsageRequests(Vec<crate::usage::UsageRequestRecord>, ReplyTx<usize>),
    AttributeUsageRuns(Vec<crate::usage::RunAttribution>),
    UpsertThreads(
        crate::threads::ThreadWriter,
        Vec<crate::threads::ThreadUpsert>,
        Option<ReplyTx<usize>>,
    ),
    AppendEvent(Option<String>, Event, ReplyTx),
    AppendStreamEvent(String, Event, ReplyTx),
    RecordCatalogUpdate(CatalogUpdateRecord, ReplyTx),
    Memory(crate::repo::memory::Mutation, ReplyTx),
    RecordImprovementCandidate(
        String,
        crate::improvement::NewImprovementCandidate,
        crate::improvement::ImprovementWritePolicy,
        Option<String>,
        ReplyTx<crate::improvement::ImprovementRecordOutcome>,
    ),
    SaveIssueDraft(
        Box<(
            crate::issue_submissions::DraftRecord,
            String,
            Option<crate::issue_submissions::SetupProof>,
        )>,
        ReplyTx<crate::issue_submissions::SaveDraft>,
    ),
    ClaimIssue(
        crate::issue_submissions::ClaimRequest,
        ReplyTx<crate::issue_submissions::Claim>,
    ),
    FinishIssue(crate::issue_submissions::FinishRequest, ReplyTx<bool>),
    ResolveIssue(
        crate::issue_submissions::ResolveRequest,
        ReplyTx<crate::issue_submissions::ResolveOutcome>,
    ),
    SetImprovementStatus(String, crate::improvement::ImprovementStatus, ReplyTx<bool>),
    AttachImprovementDraft(String, String, ReplyTx<bool>),
    UpdateMemory(
        String,
        u64,
        crate::management::MemoryOp,
        ReplyTx<crate::management::CasOutcome>,
    ),
    UpdateImprovement(
        String,
        u64,
        crate::management::ImprovementUpdate,
        ReplyTx<crate::management::CasOutcome>,
    ),
    TaskQueue(crate::task_queue::Mutation, ReplyTx),
    AppendRunLedger(String, String, mpsc::Sender<Result<u64, StorageError>>),
    LatestRunLedger(String, ReplyTx<Option<crate::RunLedgerEntry>>),
    SaveAssistantReference(crate::AssistantReferenceRow, ReplyTx),
    AssistantReference(String, ReplyTx<Option<crate::AssistantReferenceRow>>),
    ClaimLearning(String, Vec<String>, bool, u32, ReplyTx<bool>),
    LearningJob(
        crate::learning_jobs::Write,
        ReplyTx<crate::learning_jobs::Written>,
    ),
    FileProposal(
        crate::file_proposals::Write,
        i64,
        ReplyTx<crate::file_proposals::Written>,
    ),
    SaveThreadStartState(crate::thread_start::ThreadStartState, ReplyTx<bool>),
    SaveEvalSample(crate::eval_sample::EvalSample, ReplyTx),
    DeleteEvalSample(String, ReplyTx<bool>),
    CreateUserQuestionGroup(
        Vec<event_bus::UserQuestion>,
        Option<Box<crate::question_refs::AskExtras>>,
        ReplyTx<crate::question_refs::CreatedGroup>,
    ),
    BindUserQuestions(String, String, Vec<String>, ReplyTx),
    AnswerUserQuestionGroup(
        String,
        Vec<crate::GroupAnswerItem>,
        event_bus::AnswerOrigin,
        Vec<crate::ReviewEvidenceRow>,
        ReplyTx<crate::GroupAnswered>,
    ),
    UpsertRunContext(crate::RunContextRecord, ReplyTx<crate::RunContextReceipt>),
    SaveResumeIntent(
        crate::resume_intent::ResumeIntentRecord,
        Option<String>,
        IntentReplyTx<()>,
    ),
    SaveLiveResumeIntent(
        crate::resume_intent::ResumeIntentRecord,
        Option<bool>,
        IntentReplyTx<crate::resume_intent::LiveResumeIntentWrite>,
    ),
    RetireResumeIntent(
        crate::resume_intent::ResumeIntentRecord,
        IntentReplyTx<crate::resume_intent::ResumeIntentWriteOutcome>,
    ),
    StopUnregisteredResumeIntent(
        crate::resume_intent::ResumeIntentRecord,
        IntentReplyTx<crate::resume_intent::ResumeIntentWriteOutcome>,
    ),
    Barrier(
        Option<crate::recovery::restart::clean_stop::SealCommit>,
        ReplyTx,
    ),
    #[cfg(feature = "test-support")]
    ObserveCleanStop(crate::test_support::CleanStopWriterObserver, ReplyTx),
    Recovery(crate::recovery::Write, ReplyTx<crate::recovery::Written>),
    AppendIndexedNote(String, String, ReplyTx<crate::thread_index::NoteReceipt>),
    SaveSnapshotBundle(Box<crate::thread_index::SnapshotWrite>, SnapshotReplyTx),
    SaveSnapshotBundleWithResumeIntent(
        Box<crate::thread_index::SnapshotWrite>,
        crate::resume_intent::ResumeIntentRecord,
        resume_intent::SnapshotIntentExpectation,
        IntentReplyTx<crate::thread_index::SnapshotReceipt, crate::thread_index::SnapshotApiError>,
    ),
    SaveSnapshotBundleWithEvidence(
        Box<crate::thread_index::SnapshotWrite>,
        Vec<crate::ReviewEvidenceRow>,
        Vec<crate::LineageEdge>,
        Option<String>,
        crate::HostInputWrite,
        Option<crate::resume_intent::RecoveryContinueFence>,
        Option<Arc<dyn crate::thread_index::SnapshotCommitGate>>,
        SnapshotReplyTx<(
            crate::thread_index::SnapshotReceipt,
            Vec<crate::HostInputTransition>,
        )>,
    ),
    RecordReviewEvidenceWithEdges(
        Vec<crate::ReviewEvidenceRow>,
        Vec<crate::LineageEdge>,
        Option<String>,
        ReplyTx,
    ),
    RecordReviewLineageEdge(Vec<crate::LineageEdge>, ReplyTx),
    UpsertRunContextWithEvidence(
        crate::RunContextRecord,
        Vec<crate::ReviewEvidenceRow>,
        Vec<crate::LineageEdge>,
        Option<String>,
        crate::HostInputWrite,
        ReplyTx<Vec<crate::HostInputTransition>>,
    ),
    UpsertRunContextWithReceipts(
        crate::RunContextRecord,
        crate::HostInputWrite,
        ReplyTx<(crate::RunContextReceipt, Vec<crate::HostInputTransition>)>,
    ),
    AppendHostInputAccepted(
        Vec<crate::ReviewEvidenceRow>,
        Vec<crate::LineageEdge>,
        Option<String>,
        crate::HostInputReceipt,
        Option<crate::thread_root_start::ThreadRootStart>,
        ReplyTx<u32>,
    ),
    TransitionHostInputs(
        Vec<crate::HostInputTransition>,
        ReplyTx<Vec<crate::HostInputTransition>>,
    ),
    UpdateHostInputReceipts(String, String, ReplyTx<Vec<String>>),
    HostInputReceipts(Vec<String>, ReplyTx<Vec<crate::HostInputReceipt>>),
    RecordHostChatSubmission(
        crate::HostChatSubmission,
        Option<crate::HostChatSubmissionEdit>,
        ReplyTx<bool>,
    ),
    HostChatSubmissions(Vec<String>, ReplyTx<Vec<crate::HostChatSubmissionState>>),
    TombstonedRuns(Vec<String>, ReplyTx<Vec<String>>),
    HostInputReceiptsForRun(String, ReplyTx<Vec<crate::HostInputReceipt>>),
    CompareAndSwapRunContextRestoreState(String, String, String, bool, ReplyTx<bool>),
    InvalidateRunContext(String, ReplyTx),
    Reconcile(ReconcileReplyTx),
    FlushUsage(ReplyTx),
    Checkpoint(ReplyTx),
    Index(index::IndexCommand),
    Statistics(ReplyTx<StorageStatistics>),
    ReclaimStep(
        crate::thread_retention::ReclaimBudget,
        ReplyTx<crate::thread_retention::ReclaimProgress>,
    ),
    ReclaimMarkFiles(String, crate::thread_retention::FilesOutcome, ReplyTx<bool>),
    RecordArtifactRef(crate::artifact_refs::ArtifactRef, ReplyTx),
    RemoveArtifactRefs(Vec<String>, ReplyTx<usize>),
    RetentionBackfillStep(usize, ReplyTx<crate::BackfillProgress>),
    RetainToolBodies(
        Arc<crate::WriterLeases>,
        crate::thread_retention::tool_bodies::Request,
        Arc<dyn crate::thread_retention::online::CommitFence>,
        ReplyTx<crate::thread_retention::tool_bodies::Progress>,
    ),
    ConfirmRetentionOnline(
        Arc<crate::WriterLeases>,
        crate::thread_retention::online::OnlineRequest,
        crate::thread_retention::online::OnlineBudget,
        Arc<dyn crate::thread_retention::online::CommitFence>,
        ReplyTx<crate::thread_retention::online::OnlineOutcome>,
    ),
    EnsureRetentionBinding(
        Arc<crate::WriterLeases>,
        crate::thread_retention::BindingInput,
        i64,
        ReplyTx,
    ),
    DiagnosticCleanupStatus(DiagnosticCleanupScope, ReplyTx<cleanup::CleanupStatus>),
    CleanupDiagnosticBatch(
        DiagnosticCleanupScope,
        Option<crate::repo::event::diagnostic::Cursor>,
        crate::repo::event::diagnostic::Cursor,
        ReplyTx<(
            DiagnosticCleanupSummary,
            Option<crate::repo::event::diagnostic::Cursor>,
        )>,
    ),
    ReclaimDiagnosticSpace(u64, ReplyTx<cleanup::ReclaimStep>),
    /// Work on the lane ledger; the job sends its own reply.
    Lane(lanes::LaneJob),
    /// Work on the pull request tables (ADR 0043), with the same contract as `Lane`.
    PullRequest(lanes::LaneJob),
    /// One administrative audit command; the callback is called after its transaction.
    AdminAudit(
        crate::admin_audit::AuditWrite,
        crate::admin_audit::AuditReplyCallback,
    ),
    Shutdown,
}

/// writer のメモリ内統計。取得してもDB・イベント・ログへの書き込みは発生しません。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct StorageStatistics {
    pub events_written: u64,
    pub event_payload_bytes: u64,
    pub event_write_failures: u64,
    /// Events refused because their run or thread was deleted by retention.
    pub events_rejected_tombstoned: u64,
    pub append_total_micros: u64,
    pub max_append_micros: u64,
    pub usage_flushes: u64,
    pub usage_buckets_written: u64,
    pub maintenance_runs: u64,
    pub history_build_commands: u64,
    pub history_build_total_micros: u64,
    pub max_history_build_micros: u64,
}

/// single-writer スレッドの所有権と終了処理を保持します。
pub struct Storage(StorageHandle, Option<JoinHandle<()>>);

impl Storage {
    /// ファイル DB を開き、専用 writer スレッドを開始します。
    pub fn open(config: StorageConfig) -> Result<Self, StorageError> {
        let lease = crate::maintenance::offline::writer_lease(&config.db_path)?;
        Self::open_with_lease(config, lease)
    }

    /// Like [`Self::open`], for a caller that already holds the database lease
    /// shared (see [`crate::SharedLeases::db_lease`]). The writer thread keeps
    /// `db_lease` until it exits; the lock outlives it while another handle on the
    /// same lease is alive. This also takes the direct writer lease shared; cores
    /// must reuse their typed exclusive lease through `open_with_writer_lease`.
    pub fn open_with_lease(
        config: StorageConfig,
        db_lease: std::fs::File,
    ) -> Result<Self, StorageError> {
        let writer = crate::DbWriterLease::shared(&config.db_path)?;
        Self::open_with_writer_lease(config, db_lease, writer)
    }

    /// Reuse the core's already-held DB writer lease; never relock through another FD.
    pub fn open_with_writer_lease(
        config: StorageConfig,
        db_lease: std::fs::File,
        writer_lease: crate::DbWriterLease,
    ) -> Result<Self, StorageError> {
        writer_lease.validate(&config.db_path)?;
        let database = Database::open(&config)?;
        writer_lease.bind_identity(&config.db_path)?;
        let released = crate::resume_intent::release_inactive_payloads(&database.conn)?;
        if released > 0 {
            tracing::info!(
                intents = released,
                "inactive resume intent provider messages or compaction copies released"
            );
        }
        let lease = (db_lease, writer_lease);
        let initial_size = file_sizes(&config.db_path)?.total();
        let over_limit = initial_size >= config.hard_limits.max_db_bytes;
        log_size_state(initial_size, &config.hard_limits, over_limit);
        let soft_warned = !over_limit
            && initial_size as f64
                >= config.hard_limits.max_db_bytes as f64 * config.hard_limits.soft_warn_ratio;
        let temp_bytes = temp_files_bytes(&config.db_path)?;
        let temp_warned = temp_exceeded(temp_bytes, config.temp_warn_bytes);
        log_temp_state(temp_bytes, config.temp_warn_bytes, temp_warned);
        let (tx, rx) = mpsc::sync_channel(config.channel_capacity);
        let ledger_clock = Arc::new(crate::thread_ledger_fence::ThreadLedgerClock::default());
        let writer_clock = ledger_clock.clone();
        let max_event_bytes = config.hard_limits.max_event_bytes;
        let reader_config = Arc::new(config.clone());
        // Settings are applied (and versions recorded) before any command runs.
        let index = index::IndexJob::new(&database.conn, &config);
        let writer = std::thread::Builder::new()
            .name("storage-writer".into())
            .spawn(move || {
                let _lease = lease;
                run_writer_with_index(
                    database.conn,
                    rx,
                    config,
                    index,
                    writer_clock,
                    StartState {
                        soft_warned,
                        over_limit_warned: over_limit,
                        temp_warned,
                    },
                )
            })
            .map_err(|error| StorageError::Io(error.to_string()))?;
        Ok(Self(
            StorageHandle(
                tx,
                max_event_bytes,
                reader_config,
                Default::default(),
                Default::default(),
                ledger_clock,
            ),
            Some(writer),
        ))
    }

    /// 複数スレッドから共有可能な writer handle を返します。
    pub fn handle(&self) -> StorageHandle {
        self.0.clone()
    }

    /// 保留中の書き込みを完了して writer スレッドを終了します。
    pub fn close(self) {}

    fn shutdown(&mut self) {
        if let Some(writer) = self.1.take() {
            let _ = self.0.0.send(Command::Shutdown);
            let _ = writer.join();
        }
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// single-writer へ同期要求または lossy usage を送る共有 handle です。
#[derive(Debug, Clone)]
pub struct StorageHandle(
    SyncSender<Command>,
    u64,
    Arc<StorageConfig>,
    Arc<CommitObservers>,
    Arc<RequestAdmissions>,
    Arc<crate::thread_ledger_fence::ThreadLedgerClock>,
);

impl StorageHandle {
    /// Observe commands on this writer, in receive order. The callback can hold
    /// an Accept ACK after its commit, independently of the async audit task.
    #[cfg(feature = "test-support")]
    pub fn observe_clean_stop_for_test(
        &self,
        observer: crate::test_support::CleanStopWriterObserver,
    ) -> Result<(), StorageError> {
        self.request(|reply| Command::ObserveCleanStop(observer, reply))
    }

    /// Observe this writer's `save_resume_intent` requests on the sending side,
    /// between a successful send and the wait for its ACK.
    #[cfg(feature = "test-support")]
    pub fn observe_resume_intent_sent_for_test(
        &self,
        observer: crate::test_support::ResumeIntentSentObserver,
    ) {
        *self.3.resume_intent_sent.lock().unwrap() = Some(observer);
    }

    pub(crate) fn thread_ledger_clock(
        &self,
    ) -> &Arc<crate::thread_ledger_fence::ThreadLedgerClock> {
        &self.5
    }
}

/// A memory-only registration kept until the synchronous writer ACK.
pub trait MutationAdmission: Send {
    fn persistence_failed(&mut self);
}

/// Marks the runtime's global (unscoped) retention admission.
///
/// A writer API that attributes a new root to a thread takes `&dyn HeldGlobalAdmission`, so the
/// caller states that it holds that admission for the whole call. The trait cannot check the
/// claim: only that admission may implement it.
pub trait HeldGlobalAdmission {}
type AdmissionFactory = dyn Fn(Option<String>) -> Box<dyn MutationAdmission> + Send + Sync;
#[derive(Default)]
struct RequestAdmissions(std::sync::OnceLock<Arc<AdmissionFactory>>);
impl std::fmt::Debug for RequestAdmissions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestAdmissions").finish_non_exhaustive()
    }
}

/// Called after a usage ledger write has committed, with the run of each record
/// written (`None` for a request that belongs to no run).
pub type UsageCommitObserver = dyn Fn(&[Option<String>]) + Send + Sync;

/// Called after a run's `AgentRunStateChanged` row has committed, with the id of the run. It
/// carries no phase and no time: the log holds them, and a reader asks it.
pub type StateChangeObserver = dyn Fn(&str) + Send + Sync;

#[derive(Default)]
struct CommitObservers {
    events: std::sync::Mutex<Vec<std::sync::Weak<dyn Fn() + Send + Sync>>>,
    usage: std::sync::Mutex<Vec<std::sync::Weak<UsageCommitObserver>>>,
    states: std::sync::Mutex<Vec<std::sync::Weak<StateChangeObserver>>>,
    #[cfg(feature = "test-support")]
    resume_intent_sent: std::sync::Mutex<Option<crate::test_support::ResumeIntentSentObserver>>,
}
impl std::fmt::Debug for CommitObservers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitObservers").finish_non_exhaustive()
    }
}
impl CommitObservers {
    fn notify(&self) {
        let observers: Vec<_> = {
            let mut observers = self.events.lock().unwrap();
            observers.retain(|o| o.strong_count() > 0);
            observers
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .collect()
        };
        for observer in observers {
            observer();
        }
    }

    fn notify_usage(&self, runs: &[Option<String>]) {
        let observers: Vec<_> = {
            let mut observers = self.usage.lock().unwrap();
            observers.retain(|o| o.strong_count() > 0);
            observers
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .collect()
        };
        for observer in observers {
            observer(runs);
        }
    }

    /// Tell the state observers of a committed `AgentRunStateChanged`; any other event is not
    /// theirs.
    fn notify_state(&self, event: &Event) {
        let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            ..
        }) = &event.kind
        else {
            return;
        };
        let observers: Vec<_> = {
            let mut observers = self.states.lock().unwrap();
            observers.retain(|o| o.strong_count() > 0);
            observers
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .collect()
        };
        for observer in observers {
            observer(run_id);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static REQUESTS_FORBIDDEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl StorageHandle {
    pub(crate) fn history_start(
        &self,
        run: &str,
        budget: crate::history::build::BuildBudget,
    ) -> Result<crate::history::build::BuildProgress, StorageError> {
        self.request(|reply| {
            Command::History(crate::history::background::Write::Start(
                run.into(),
                budget,
                reply,
            ))
        })
    }
    pub(crate) fn history_apply(
        &self,
        batch: crate::history::build::PreparedStep,
    ) -> Result<crate::history::build::BuildProgress, StorageError> {
        self.request(|reply| {
            Command::History(crate::history::background::Write::Apply(
                Box::new(batch),
                reply,
            ))
        })
    }
    pub(crate) fn history_discover(
        &self,
        after: i64,
        rows: Vec<(i64, Option<String>)>,
    ) -> Result<usize, StorageError> {
        self.request(|reply| {
            Command::History(crate::history::background::Write::Discover(
                after, rows, reply,
            ))
        })
    }
    /// Poll a memory-only synchronous scope. The prohibition never crosses an
    /// await or thread boundary, and unwinding restores the prior scope.
    #[cfg(any(test, feature = "test-support"))]
    pub fn without_blocking_requests_for_test<T>(body: impl FnOnce() -> T) -> T {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                REQUESTS_FORBIDDEN.with(|flag| flag.set(self.0));
            }
        }
        let restore = Restore(REQUESTS_FORBIDDEN.with(|flag| flag.replace(true)));
        let result = body();
        drop(restore);
        result
    }

    /// Register a nonblocking wake-up after a successful local event-log commit.
    /// Notifications may coalesce; readers must follow their durable event ID.
    /// Retain the callback to stay subscribed; dropping it unregisters lazily.
    pub fn observe_event_commits(&self, observer: &Arc<dyn Fn() + Send + Sync>) {
        self.3.events.lock().unwrap().push(Arc::downgrade(observer));
    }

    /// Register a callback for each usage ledger write that has committed, with
    /// the run of each record written. It runs on the thread that asked for the write,
    /// after the commit and only when the write succeeded, so a reader that it
    /// wakes sees the rows. It must not block or do I/O: store what it needs and
    /// wake the worker that does. Retain the callback to stay subscribed;
    /// dropping it unregisters lazily.
    pub fn observe_usage_commits(&self, observer: &Arc<UsageCommitObserver>) {
        self.3.usage.lock().unwrap().push(Arc::downgrade(observer));
    }

    /// Register a callback for each `AgentRunStateChanged` row that has committed, with the
    /// run it names. It runs on the thread that asked for the append, after the writer's
    /// acknowledgement and only when the append succeeded; a failed append and every other
    /// event are not announced. It must not block or do I/O. Retain the callback to stay
    /// subscribed; dropping it unregisters lazily.
    pub fn observe_state_changes(&self, observer: &Arc<StateChangeObserver>) {
        self.3.states.lock().unwrap().push(Arc::downgrade(observer));
    }

    /// Core-local memory-only registration retained through the synchronous writer ACK.
    /// The callback must not perform I/O or acquire non-admission locks.
    pub fn install_request_admission(
        &self,
        factory: Arc<dyn Fn(Option<String>) -> Box<dyn MutationAdmission> + Send + Sync>,
    ) -> bool {
        self.4.0.set(factory).is_ok()
    }
    pub(crate) fn request_admission(&self) -> Option<Box<dyn MutationAdmission>> {
        self.request_admission_for(None)
    }

    /// Validate a scoped capability against this writer, not a caller-supplied DB path.
    pub fn confirm_retention_online(
        &self,
        authority: &crate::thread_retention::AutoArchiveAuthority<'_>,
        request: crate::thread_retention::online::OnlineRequest,
        budget: crate::thread_retention::online::OnlineBudget,
        fence: Arc<dyn crate::thread_retention::online::CommitFence>,
    ) -> Result<crate::thread_retention::online::OnlineOutcome, StorageError> {
        let leases = authority.owned_leases();
        self.request(|reply| Command::ConfirmRetentionOnline(leases, request, budget, fence, reply))
    }

    /// One bounded display-body unit. This doesn't register foreground admission;
    /// its commit is conditional on the caller's runtime/workspace fence.
    pub fn retain_tool_bodies(
        &self,
        authority: &crate::thread_retention::AutoArchiveAuthority<'_>,
        request: crate::thread_retention::tool_bodies::Request,
        fence: Arc<dyn crate::thread_retention::online::CommitFence>,
    ) -> Result<crate::thread_retention::tool_bodies::Progress, StorageError> {
        let result = self.request(|reply| {
            Command::RetainToolBodies(authority.owned_leases(), request, fence, reply)
        })?;
        if result.changed != 0 {
            self.3.notify();
        }
        Ok(result)
    }

    /// Establish the DB half after the ownership-root binding is durable.
    pub fn ensure_retention_binding(
        &self,
        authority: &crate::thread_retention::AutoArchiveAuthority<'_>,
        binding: crate::thread_retention::BindingInput,
        now_ns: i64,
    ) -> Result<(), StorageError> {
        let leases = authority.owned_leases();
        self.request(|reply| Command::EnsureRetentionBinding(leases, binding, now_ns, reply))
    }

    pub fn validate_auto_archive_authority(
        &self,
        authority: &crate::thread_retention::AutoArchiveAuthority<'_>,
        root: &std::path::Path,
    ) -> Result<(), StorageError> {
        authority.validate(&self.2.db_path, root)
    }

    /// Serialized payload limit, retained in memory without contacting the writer.
    pub fn max_event_bytes(&self) -> u64 {
        self.1
    }

    /// Persist a bounded clarification before publishing it to a user.
    pub fn create_user_question(
        &self,
        question: &event_bus::UserQuestion,
    ) -> Result<(), StorageError> {
        self.create_user_questions(vec![question.clone()])
    }

    /// Insert a requester's questions in input order, or insert none.
    pub fn create_user_questions(
        &self,
        questions: Vec<event_bus::UserQuestion>,
    ) -> Result<(), StorageError> {
        self.create_user_question_group(questions, None).map(drop)
    }
    /// Inserts one group with what it refers to, closing the group it replaces, in one
    /// transaction: all of it commits or none of it.
    pub fn create_user_question_group(
        &self,
        questions: Vec<event_bus::UserQuestion>,
        extras: Option<crate::question_refs::AskExtras>,
    ) -> Result<crate::question_refs::CreatedGroup, StorageError> {
        self.request(|reply| {
            Command::CreateUserQuestionGroup(questions, extras.map(Box::new), reply)
        })
    }
    /// Link explicitly selected questions from a prior run to its continuation.
    pub fn bind_user_questions(
        &self,
        source: &str,
        target: &str,
        ids: &[String],
    ) -> Result<(), StorageError> {
        self.request(|reply| {
            Command::BindUserQuestions(source.into(), target.into(), ids.to_vec(), reply)
        })
    }
    /// Answers every question of a group, with the recipients' review evidence, in one
    /// transaction: all of it commits or none of it. The first complete answer wins; an
    /// identical repeat by the same answerer is [`crate::GroupAnswered::Repeated`] and
    /// stores no evidence.
    pub fn answer_user_question_group(
        &self,
        group_id: &str,
        answers: &[crate::GroupAnswerItem],
        origin: &event_bus::AnswerOrigin,
        evidence: &[crate::ReviewEvidenceRow],
    ) -> Result<crate::GroupAnswered, StorageError> {
        self.request(|reply| {
            Command::AnswerUserQuestionGroup(
                group_id.into(),
                answers.to_vec(),
                origin.clone(),
                evidence.to_vec(),
                reply,
            )
        })
    }

    /// Appends to a cross-session stream, retaining daily, event and database limits.
    pub fn append_stream_event(&self, stream_id: &str, event: &Event) -> Result<(), StorageError> {
        let result = self
            .request(|reply| Command::AppendStreamEvent(stream_id.into(), event.clone(), reply));
        // The event bridge writes every event of a running core through here, so the commit
        // observers (the host projection reads the committed rows when woken) hear of it as
        // they do of `append_event`.
        if result.is_ok() {
            self.3.notify();
            self.3.notify_state(event);
        }
        result
    }

    /// Append a complete, guarded note revision of up to 8192 bytes; empty clears it.
    ///
    /// # Errors
    /// Returns an error for invalid bodies, SQLite failure or a closed writer.
    pub fn append_run_ledger(&self, run_id: &str, body: &str) -> Result<u64, StorageError> {
        let (reply, result) = mpsc::channel();
        self.0
            .send(Command::AppendRunLedger(run_id.into(), body.into(), reply))
            .map_err(|_| StorageError::WriterClosed)?;
        result.recv().map_err(|_| StorageError::WriterClosed)?
    }

    /// Read the latest complete note revision after all earlier writer requests.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn latest_run_ledger(
        &self,
        run_id: &str,
    ) -> Result<Option<crate::RunLedgerEntry>, StorageError> {
        self.request(|reply| Command::LatestRunLedger(run_id.into(), reply))
    }

    /// Save an immutable assistant reference; identical retries preserve consumption.
    ///
    /// # Errors
    /// Rejects conflicting IDs, invalid text or persistence failure.
    pub fn save_assistant_reference(
        &self,
        row: &crate::AssistantReferenceRow,
    ) -> Result<(), StorageError> {
        self.request(|reply| Command::SaveAssistantReference(row.clone(), reply))
    }

    /// Resolve a durable assistant reference, including its consumed state.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn assistant_reference(
        &self,
        id: &str,
    ) -> Result<Option<crate::AssistantReferenceRow>, StorageError> {
        self.request(|reply| Command::AssistantReference(id.into(), reply))
    }

    /// Atomically admit a pipeline once, with UTC daily quota and source deduplication.
    /// Goal pipelines may reuse roots of earlier goals, but never roots already learned
    /// through the legacy run-completion path. Claims are not retried after a crash.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn claim_learning(
        &self,
        task: &str,
        roots: &[String],
        goal: bool,
        daily_limit: u32,
    ) -> Result<bool, StorageError> {
        self.request(|reply| {
            Command::ClaimLearning(task.into(), roots.to_vec(), goal, daily_limit, reply)
        })
    }

    /// Record a thread's start state; the first state of a thread wins and later
    /// saves return `false`. Secret-bearing content is stored as not replayable.
    ///
    /// # Errors
    /// Rejects content over the size limit, invalid paths or persistence failure.
    pub fn save_thread_start_state(
        &self,
        state: crate::thread_start::ThreadStartState,
    ) -> Result<bool, StorageError> {
        self.request(|reply| Command::SaveThreadStartState(state, reply))
    }

    /// Pin a thread as an evaluation sample, or replace the problem and focus
    /// roles of its existing sample.
    ///
    /// # Errors
    /// Rejects threads without a replayable start state, an empty or secret-bearing
    /// problem or persistence failure.
    pub fn save_eval_sample(
        &self,
        sample: crate::eval_sample::EvalSample,
    ) -> Result<(), StorageError> {
        self.request(|reply| Command::SaveEvalSample(sample, reply))
    }

    /// Unpin a thread's evaluation sample; returns whether one existed.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn delete_eval_sample(&self, thread_id: &str) -> Result<bool, StorageError> {
        self.request(|reply| Command::DeleteEvalSample(thread_id.into(), reply))
    }

    /// Replace the stored snapshot for a run; the last write wins. The run's
    /// thread binding is updated in the same transaction.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn upsert_run_context(&self, record: &crate::RunContextRecord) -> Result<(), StorageError> {
        self.upsert_run_context_receipt(record).map(drop)
    }

    /// Persist and return the identity of redacted bytes after the SQLite commit.
    /// The receipt does not fence later writes.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn upsert_run_context_receipt(
        &self,
        record: &crate::RunContextRecord,
    ) -> Result<crate::RunContextReceipt, StorageError> {
        self.request(|reply| Command::UpsertRunContext(record.clone(), reply))
    }

    /// Append a note revision (empty clears) and advance the run's index source
    /// in the same transaction; the receipt is returned after commit.
    ///
    /// # Errors
    /// Returns an error for invalid bodies, SQLite failure or a closed writer.
    pub fn append_indexed_note(
        &self,
        run_id: &str,
        body: &str,
    ) -> Result<crate::thread_index::NoteReceipt, StorageError> {
        self.request(|reply| Command::AppendIndexedNote(run_id.into(), body.into(), reply))
    }

    /// Atomically save a redacted snapshot with its binding, provenance sidecar,
    /// source revision and index state (ADR 0041 R1). The receipt exists only
    /// after commit; on error nothing was saved.
    ///
    /// # Errors
    /// Rejects revision conflicts, invalid JSON, SQLite failure or a closed writer.
    pub fn save_snapshot_bundle(
        &self,
        write: &crate::thread_index::SnapshotWrite,
    ) -> Result<crate::thread_index::SnapshotReceipt, crate::thread_index::SnapshotApiError> {
        self.snapshot_request(|reply| Command::SaveSnapshotBundle(Box::new(write.clone()), reply))
    }

    /// [`Self::save_snapshot_bundle`] in the same transaction as evidence,
    /// lineage and an optional one-time reference consumption.
    ///
    /// # Errors
    /// Rejects consumed references, invalid snapshots or evidence or persistence
    /// failure.
    pub fn save_snapshot_bundle_with_evidence_and_reference_consumption(
        &self,
        write: &crate::thread_index::SnapshotWrite,
        rows: &[crate::ReviewEvidenceRow],
        edges: &[crate::LineageEdge],
        consumed_reference_id: Option<&str>,
    ) -> Result<crate::thread_index::SnapshotReceipt, crate::thread_index::SnapshotApiError> {
        self.save_snapshot_bundle_with_evidence_and_host_inputs(
            write,
            rows,
            edges,
            consumed_reference_id,
            &crate::HostInputWrite::default(),
        )
        .map(|(receipt, _)| receipt)
    }

    /// Save provenance and host-input delivery receipts in the same transaction.
    ///
    /// # Errors
    /// Rejects invalid snapshots or receipts or persistence failure.
    pub fn save_snapshot_bundle_with_host_inputs(
        &self,
        write: &crate::thread_index::SnapshotWrite,
        host_inputs: &crate::HostInputWrite,
    ) -> Result<
        (
            crate::thread_index::SnapshotReceipt,
            Vec<crate::HostInputTransition>,
        ),
        crate::thread_index::SnapshotApiError,
    > {
        self.save_snapshot_bundle_with_evidence_and_host_inputs(write, &[], &[], None, host_inputs)
    }

    /// Atomically save provenance, evidence, lineage, reference consumption and receipts.
    ///
    /// # Errors
    /// Rejects consumed references, invalid snapshots or receipts or persistence
    /// failure.
    pub fn save_snapshot_bundle_with_evidence_and_host_inputs(
        &self,
        write: &crate::thread_index::SnapshotWrite,
        rows: &[crate::ReviewEvidenceRow],
        edges: &[crate::LineageEdge],
        consumed_reference_id: Option<&str>,
        host_inputs: &crate::HostInputWrite,
    ) -> Result<
        (
            crate::thread_index::SnapshotReceipt,
            Vec<crate::HostInputTransition>,
        ),
        crate::thread_index::SnapshotApiError,
    > {
        self.snapshot_request(|reply| {
            Command::SaveSnapshotBundleWithEvidence(
                Box::new(write.clone()),
                rows.to_vec(),
                edges.to_vec(),
                consumed_reference_id.map(String::from),
                host_inputs.clone(),
                None,
                None,
                reply,
            )
        })
    }

    /// [`Self::save_snapshot_bundle_with_host_inputs`], except that the writer asks `gate`
    /// right before the final COMMIT. A refusal rolls everything back and returns
    /// [`crate::thread_index::SnapshotApiError::CommitDeclined`].
    ///
    /// # Errors
    /// As the ungated save, plus a declined commit.
    pub fn save_snapshot_bundle_with_host_inputs_gated(
        &self,
        write: &crate::thread_index::SnapshotWrite,
        host_inputs: &crate::HostInputWrite,
        gate: Arc<dyn crate::thread_index::SnapshotCommitGate>,
    ) -> Result<
        (
            crate::thread_index::SnapshotReceipt,
            Vec<crate::HostInputTransition>,
        ),
        crate::thread_index::SnapshotApiError,
    > {
        self.snapshot_request(|reply| {
            Command::SaveSnapshotBundleWithEvidence(
                Box::new(write.clone()),
                Vec::new(),
                Vec::new(),
                None,
                host_inputs.clone(),
                None,
                Some(gate),
                reply,
            )
        })
    }

    /// [`Self::save_snapshot_bundle_with_host_inputs`] taking ownership, so the
    /// writer command carries `write` without a deep copy of the full history.
    ///
    /// # Errors
    /// As [`Self::save_snapshot_bundle_with_host_inputs`].
    pub fn save_snapshot_bundle_with_host_inputs_owned(
        &self,
        write: crate::thread_index::SnapshotWrite,
        host_inputs: crate::HostInputWrite,
    ) -> Result<
        (
            crate::thread_index::SnapshotReceipt,
            Vec<crate::HostInputTransition>,
        ),
        crate::thread_index::SnapshotApiError,
    > {
        self.snapshot_request(|reply| {
            Command::SaveSnapshotBundleWithEvidence(
                Box::new(write),
                Vec::new(),
                Vec::new(),
                None,
                host_inputs,
                None,
                None,
                reply,
            )
        })
    }

    /// [`Self::save_snapshot_bundle_with_host_inputs_gated`] taking ownership,
    /// so the writer command carries `write` without a deep copy of the full
    /// history.
    ///
    /// # Errors
    /// As [`Self::save_snapshot_bundle_with_host_inputs_gated`].
    pub fn save_snapshot_bundle_with_host_inputs_gated_owned(
        &self,
        write: crate::thread_index::SnapshotWrite,
        host_inputs: crate::HostInputWrite,
        gate: Arc<dyn crate::thread_index::SnapshotCommitGate>,
    ) -> Result<
        (
            crate::thread_index::SnapshotReceipt,
            Vec<crate::HostInputTransition>,
        ),
        crate::thread_index::SnapshotApiError,
    > {
        self.snapshot_request(|reply| {
            Command::SaveSnapshotBundleWithEvidence(
                Box::new(write),
                Vec::new(),
                Vec::new(),
                None,
                host_inputs,
                None,
                Some(gate),
                reply,
            )
        })
    }

    fn snapshot_request<T>(
        &self,
        command: impl FnOnce(SnapshotReplyTx<T>) -> Command,
    ) -> Result<T, crate::thread_index::SnapshotApiError> {
        let closed = || crate::thread_index::SnapshotApiError::Storage(StorageError::WriterClosed);
        let (reply, result) = mpsc::channel();
        // G3: snapshot/compaction/adoption work remains registered until its ACK.
        let mut admission = self.request_admission();
        let outcome = self
            .0
            .send(command(reply))
            .map_err(|_| closed())
            .and_then(|()| result.recv().map_err(|_| closed()))
            .and_then(|r| r);
        if let Err(crate::thread_index::SnapshotApiError::Storage(error)) = &outcome
            && matches!(
                error,
                StorageError::Sqlite(_) | StorageError::Io(_) | StorageError::WriterClosed
            )
            && let Some(guard) = admission.as_mut()
        {
            guard.persistence_failed();
        }
        outcome
    }

    /// Persist an idempotent evidence batch without truncating or redacting user text.
    ///
    /// # Errors
    /// Rejects oversized or secret-bearing text, SQLite failure or a closed writer.
    pub fn record_review_evidence(
        &self,
        rows: &[crate::ReviewEvidenceRow],
    ) -> Result<(), StorageError> {
        self.append_review_evidence_with_reference_consumption(rows, &[], None)
    }

    /// Atomically persist evidence and lineage without requiring a run snapshot.
    ///
    /// # Errors
    /// Rejects invalid evidence, SQLite failure or a closed writer.
    pub fn record_review_evidence_with_edges(
        &self,
        rows: &[crate::ReviewEvidenceRow],
        edges: &[crate::LineageEdge],
    ) -> Result<(), StorageError> {
        self.append_review_evidence_with_reference_consumption(rows, edges, None)
    }

    /// Atomically append evidence and lineage, consuming an optional approval once.
    ///
    /// # Errors
    /// Rejects missing or consumed references, invalid evidence or persistence failure.
    pub fn append_review_evidence_with_reference_consumption(
        &self,
        rows: &[crate::ReviewEvidenceRow],
        edges: &[crate::LineageEdge],
        consumed_reference_id: Option<&str>,
    ) -> Result<(), StorageError> {
        self.request(|reply| {
            Command::RecordReviewEvidenceWithEdges(
                rows.to_vec(),
                edges.to_vec(),
                consumed_reference_id.map(String::from),
                reply,
            )
        })
    }

    /// Persist explicit lineage edges as one idempotent batch.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn record_review_lineage_edge(
        &self,
        edges: &[crate::LineageEdge],
    ) -> Result<(), StorageError> {
        self.request(|reply| Command::RecordReviewLineageEdge(edges.to_vec(), reply))
    }

    /// Atomically replace a snapshot and persist its evidence and lineage edges.
    ///
    /// # Errors
    /// Rejects invalid snapshots or evidence, SQLite failure or a closed writer.
    pub fn upsert_run_context_with_evidence(
        &self,
        record: &crate::RunContextRecord,
        rows: &[crate::ReviewEvidenceRow],
        edges: &[crate::LineageEdge],
    ) -> Result<(), StorageError> {
        self.upsert_run_context_with_evidence_and_reference_consumption(record, rows, edges, None)
    }

    /// Atomically replace context and append evidence and lineage, consuming an approval once.
    ///
    /// # Errors
    /// Rejects missing or consumed references, invalid snapshots or evidence or
    /// persistence failure.
    pub fn upsert_run_context_with_evidence_and_reference_consumption(
        &self,
        record: &crate::RunContextRecord,
        rows: &[crate::ReviewEvidenceRow],
        edges: &[crate::LineageEdge],
        consumed_reference_id: Option<&str>,
    ) -> Result<(), StorageError> {
        self.upsert_run_context_with_evidence_and_host_inputs(
            record,
            rows,
            edges,
            consumed_reference_id,
            &crate::HostInputWrite::default(),
        )
        .map(drop)
    }

    /// [`Self::upsert_run_context_with_evidence_and_reference_consumption`] that
    /// also applies receipt changes, returning the transitions that took effect.
    ///
    /// # Errors
    /// Rejects missing or consumed references, invalid snapshots, evidence or receipts,
    /// a duplicate prompt ID or persistence failure.
    pub fn upsert_run_context_with_evidence_and_host_inputs(
        &self,
        record: &crate::RunContextRecord,
        rows: &[crate::ReviewEvidenceRow],
        edges: &[crate::LineageEdge],
        consumed_reference_id: Option<&str>,
        host_inputs: &crate::HostInputWrite,
    ) -> Result<Vec<crate::HostInputTransition>, StorageError> {
        self.request(|reply| {
            Command::UpsertRunContextWithEvidence(
                record.clone(),
                rows.to_vec(),
                edges.to_vec(),
                consumed_reference_id.map(String::from),
                host_inputs.clone(),
                reply,
            )
        })
    }

    /// Replace a snapshot and apply receipt changes in one transaction.
    /// Returns the snapshot identity and the transitions that took effect.
    ///
    /// # Errors
    /// Rejects invalid snapshots or receipts, SQLite failure or a closed writer; nothing
    /// is written then.
    pub fn upsert_run_context_with_receipts(
        &self,
        record: &crate::RunContextRecord,
        host_inputs: &crate::HostInputWrite,
    ) -> Result<(crate::RunContextReceipt, Vec<crate::HostInputTransition>), StorageError> {
        self.request(|reply| {
            Command::UpsertRunContextWithReceipts(record.clone(), host_inputs.clone(), reply)
        })
    }

    /// Record that the runtime accepted a host submission: its evidence and
    /// lineage, the approval it consumes and its receipt commit together. Returns how many
    /// pull request auto-fix guards a user input could not reset (they are skipped and the
    /// rest is committed).
    ///
    /// # Errors
    /// Rejects missing or consumed references, oversized or secret-bearing text, a
    /// duplicate prompt ID or persistence failure.
    pub fn append_host_input_accepted(
        &self,
        rows: &[crate::ReviewEvidenceRow],
        edges: &[crate::LineageEdge],
        consumed_reference_id: Option<&str>,
        receipt: &crate::HostInputReceipt,
    ) -> Result<u32, StorageError> {
        self.request(|reply| {
            Command::AppendHostInputAccepted(
                rows.to_vec(),
                edges.to_vec(),
                consumed_reference_id.map(String::from),
                receipt.clone(),
                None,
                reply,
            )
        })
    }

    /// [`Self::append_host_input_accepted`] for the first input of a new conversation root: the
    /// record of how the root began (`start`) commits in the same transaction, so a refused
    /// input leaves no record and an accepted one always has it.
    ///
    /// `_held` is the caller's statement that it holds the runtime's global retention admission
    /// for the whole call, from before it inspected the thread to attribute the root until this
    /// call returns. Online deletion cannot seal while that admission is held, so a family cannot
    /// be confirmed between the inspection and this commit. The writer's own admission stays
    /// scoped to `r:<run>` and keeps a failed write of this run.
    ///
    /// # Errors
    /// As [`Self::append_host_input_accepted`]; a tombstoned thread or run also fails and
    /// nothing is written then.
    pub fn append_host_input_accepted_with_root_start(
        &self,
        _held: &dyn HeldGlobalAdmission,
        rows: &[crate::ReviewEvidenceRow],
        edges: &[crate::LineageEdge],
        consumed_reference_id: Option<&str>,
        receipt: &crate::HostInputReceipt,
        start: &crate::thread_root_start::ThreadRootStart,
    ) -> Result<u32, StorageError> {
        self.request(|reply| {
            Command::AppendHostInputAccepted(
                rows.to_vec(),
                edges.to_vec(),
                consumed_reference_id.map(String::from),
                receipt.clone(),
                Some(start.clone()),
                reply,
            )
        })
    }

    /// Move `Accepted` receipts to a final state without a snapshot; returns
    /// the transitions that took effect.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn transition_host_inputs(
        &self,
        transitions: &[crate::HostInputTransition],
    ) -> Result<Vec<crate::HostInputTransition>, StorageError> {
        self.request(|reply| Command::TransitionHostInputs(transitions.to_vec(), reply))
    }

    /// Mark every `Accepted` receipt of a run that can no longer read it as
    /// `Unknown`; returns the changed prompt IDs.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn mark_host_inputs_unknown(
        &self,
        run_id: &str,
        reason: &str,
    ) -> Result<Vec<String>, StorageError> {
        self.request(|reply| Command::UpdateHostInputReceipts(run_id.into(), reason.into(), reply))
    }

    /// Receipts for the given prompt IDs after all earlier writer requests.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn host_input_receipts(
        &self,
        prompt_ids: &[String],
    ) -> Result<Vec<crate::HostInputReceipt>, StorageError> {
        self.request(|reply| Command::HostInputReceipts(prompt_ids.to_vec(), reply))
    }

    /// What is stored under the given cloud recovery notice IDs, after all earlier writer
    /// requests. A damaged row is returned as unreadable columns and never fails the others.
    /// Missing IDs are skipped.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn cloud_recovery_notice_receipts(
        &self,
        prompt_ids: Vec<String>,
    ) -> Result<Vec<crate::NoticeReceiptRow>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::host_input_receipt::notice_rows(conn, &prompt_ids)
        })
    }

    /// Keep a fingerprint of an accepted chat message, with the `edit` data that lets a
    /// client edit or restore it. The first record for an id stays; returns whether this
    /// call stored it.
    ///
    /// # Errors
    /// Rejects an invalid record, a tombstoned run or SQLite failure.
    pub fn record_host_chat_submission(
        &self,
        submission: &crate::HostChatSubmission,
        edit: Option<&crate::HostChatSubmissionEdit>,
    ) -> Result<bool, StorageError> {
        self.request(|reply| {
            Command::RecordHostChatSubmission(submission.clone(), edit.cloned(), reply)
        })
    }

    /// The recorded chat submissions among `submission_ids`, after all earlier writer requests.
    /// A submission whose run was deleted is reported as such, without its content.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn host_chat_submissions(
        &self,
        submission_ids: &[String],
    ) -> Result<Vec<crate::HostChatSubmissionState>, StorageError> {
        self.request(|reply| Command::HostChatSubmissions(submission_ids.to_vec(), reply))
    }

    /// The runs among `run_ids` whose thread was deleted, after all earlier writer requests.
    /// A deleted run stays listed after its rows are reclaimed.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn tombstoned_runs(&self, run_ids: &[String]) -> Result<Vec<String>, StorageError> {
        self.request(|reply| Command::TombstonedRuns(run_ids.to_vec(), reply))
    }

    /// One run's receipts, oldest first, after all earlier writer requests.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn host_input_receipts_for_run(
        &self,
        run_id: &str,
    ) -> Result<Vec<crate::HostInputReceipt>, StorageError> {
        self.request(|reply| Command::HostInputReceiptsForRun(run_id.into(), reply))
    }

    /// Change restore bookkeeping only if the exact reserved descriptor still owns it.
    /// History, evidence, reference consumption and timestamps are never rolled back.
    /// Returns false when another snapshot has replaced the reservation.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn compare_and_swap_run_context_restore_state(
        &self,
        run_id: &str,
        expected_config: &str,
        retry_config: &str,
        retry_restorable: bool,
    ) -> Result<bool, StorageError> {
        self.request(|reply| {
            Command::CompareAndSwapRunContextRestoreState(
                run_id.into(),
                expected_config.into(),
                retry_config.into(),
                retry_restorable,
                reply,
            )
        })
    }

    /// Disable restore atomically without reading or rewriting legacy history payloads.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn invalidate_run_context(&self, run_id: &str) -> Result<(), StorageError> {
        self.request(|reply| Command::InvalidateRunContext(run_id.into(), reply))
    }

    pub(crate) fn queue_mutation(
        &self,
        mutation: crate::task_queue::Mutation,
    ) -> Result<(), StorageError> {
        self.request(|reply| Command::TaskQueue(mutation, reply))
    }
    pub fn append_lesson(&self, lesson: &crate::memory::Lesson) -> Result<(), StorageError> {
        self.append_lessons(std::slice::from_ref(lesson))
    }

    pub fn append_lessons(&self, lessons: &[crate::memory::Lesson]) -> Result<(), StorageError> {
        self.request(|reply| {
            Command::Memory(
                crate::repo::memory::Mutation::Candidates(lessons.to_vec()),
                reply,
            )
        })
    }

    /// Atomically account for an immutable bus observation at most once across writers.
    /// `observation` is the SHA-256 fingerprint of the original event, not a fault key.
    pub fn record_improvement_observation(
        &self,
        project: impl Into<String>,
        candidate: crate::improvement::NewImprovementCandidate,
        policy: crate::improvement::ImprovementWritePolicy,
        observation: impl Into<String>,
    ) -> Result<crate::improvement::ImprovementRecordOutcome, StorageError> {
        self.request(|reply| {
            Command::RecordImprovementCandidate(
                project.into(),
                candidate,
                policy,
                Some(observation.into()),
                reply,
            )
        })
    }

    /// Record a secret-guarded candidate under explicit deduplication and retention policy.
    /// Policy checks, insertion and eviction run atomically on the single writer.
    pub fn record_improvement_candidate(
        &self,
        project: &str,
        candidate: crate::improvement::NewImprovementCandidate,
        policy: crate::improvement::ImprovementWritePolicy,
    ) -> Result<crate::improvement::ImprovementRecordOutcome, StorageError> {
        self.request(|reply| {
            Command::RecordImprovementCandidate(project.into(), candidate, policy, None, reply)
        })
    }

    pub fn save_issue_draft(
        &self,
        draft: crate::issue_submissions::DraftRecord,
        epoch: String,
    ) -> Result<crate::issue_submissions::SaveDraft, StorageError> {
        self.request(|reply| Command::SaveIssueDraft(Box::new((draft, epoch, None)), reply))
    }

    /// Save a setup draft. The proof is checked inside the writer transaction
    /// and is not stored.
    pub fn save_setup_issue_draft(
        &self,
        draft: crate::issue_submissions::DraftRecord,
        epoch: String,
        proof: crate::issue_submissions::SetupProof,
    ) -> Result<crate::issue_submissions::SaveDraft, StorageError> {
        self.request(|reply| Command::SaveIssueDraft(Box::new((draft, epoch, Some(proof))), reply))
    }

    pub fn claim_issue(
        &self,
        request: crate::issue_submissions::ClaimRequest,
    ) -> Result<crate::issue_submissions::Claim, StorageError> {
        self.request(|reply| Command::ClaimIssue(request, reply))
    }

    pub fn finish_issue(
        &self,
        request: crate::issue_submissions::FinishRequest,
    ) -> Result<bool, StorageError> {
        self.request(|reply| Command::FinishIssue(request, reply))
    }

    pub fn resolve_issue(
        &self,
        request: crate::issue_submissions::ResolveRequest,
    ) -> Result<crate::issue_submissions::ResolveOutcome, StorageError> {
        self.request(|reply| Command::ResolveIssue(request, reply))
    }

    /// Set the review state, returning false when the candidate does not exist.
    pub fn set_improvement_status(
        &self,
        id: &str,
        status: crate::improvement::ImprovementStatus,
    ) -> Result<bool, StorageError> {
        self.request(|reply| Command::SetImprovementStatus(id.into(), status, reply))
    }

    /// Attach a secret-guarded draft reference; return false for an unknown candidate.
    ///
    /// Callers should supply only a filename (basename) or relative path; runtime drafts
    /// default to a managed directory. An absolute host path is the caller's explicit
    /// choice. Storage saves the supplied reference verbatim and performs no file I/O.
    pub fn attach_improvement_draft(
        &self,
        id: &str,
        draft_path: &str,
    ) -> Result<bool, StorageError> {
        self.request(|reply| Command::AttachImprovementDraft(id.into(), draft_path.into(), reply))
    }

    /// Do `op` to a lesson only if its revision is still `expected_revision` and its
    /// state allows `op`; check and write are one transaction on the writer.
    pub fn update_memory(
        &self,
        id: &str,
        expected_revision: u64,
        op: crate::management::MemoryOp,
    ) -> Result<crate::management::CasOutcome, StorageError> {
        self.request(|reply| Command::UpdateMemory(id.into(), expected_revision, op, reply))
    }

    /// Do `update` to an improvement candidate only if its revision is still
    /// `expected_revision` and its state allows it; check and write are one transaction.
    pub fn update_improvement(
        &self,
        id: &str,
        expected_revision: u64,
        update: crate::management::ImprovementUpdate,
    ) -> Result<crate::management::CasOutcome, StorageError> {
        self.request(|reply| {
            Command::UpdateImprovement(id.into(), expected_revision, update, reply)
        })
    }

    pub fn validate_lesson(&self, id: &str, evidence: &str) -> Result<(), StorageError> {
        self.request(|reply| {
            Command::Memory(
                crate::repo::memory::Mutation::Validate {
                    id: id.into(),
                    evidence: evidence.into(),
                },
                reply,
            )
        })
    }

    pub fn promote_lesson(&self, id: &str) -> Result<(), StorageError> {
        self.request(|reply| {
            Command::Memory(crate::repo::memory::Mutation::Promote(id.into()), reply)
        })
    }

    /// Rejects a lesson. A favorite is refused with [`StorageError::LessonFavorite`]
    /// and nothing is written.
    pub fn reject_lesson(&self, id: &str) -> Result<(), StorageError> {
        self.request(|reply| {
            Command::Memory(crate::repo::memory::Mutation::Reject(id.into()), reply)
        })
    }

    /// Sets or clears the user's approval mark on a lesson of any status except
    /// `Rejected` (refused). Setting the value it already has writes nothing.
    pub fn set_lesson_favorite(&self, id: &str, favorite: bool) -> Result<(), StorageError> {
        self.request(|reply| {
            Command::Memory(
                crate::repo::memory::Mutation::SetFavorite {
                    id: id.into(),
                    favorite,
                },
                reply,
            )
        })
    }
    /// イベントを容量制限付きで追記します。
    ///
    /// # Errors
    ///
    /// raw usage event、容量上限超過、writer の終了、credential らしき値の検出
    /// （heuristic、ADR 0008 defense-in-depth）、または永続化処理に失敗した場合に
    /// エラーを返します。
    pub fn append_event(
        &self,
        session_id: Option<&str>,
        event: &Event,
    ) -> Result<(), StorageError> {
        if matches!(event.kind, event_bus::EventKind::Usage(_)) {
            return Err(StorageError::RawUsageEventNotPersisted);
        }
        // 公開 ingress で fail-fast に検査する。writer スレッド側の
        // repo::event::append_event でも再検査される。
        let event = crate::entity::redact_tool_event(event);
        SecretGuard::from_env().check_event_kind(&event.kind)?;
        let result = self.request(|reply| {
            Command::AppendEvent(session_id.map(String::from), event.clone(), reply)
        });
        if result.is_ok() {
            self.3.notify();
            self.3.notify_state(&event);
        }
        result
    }

    /// カタログ更新履歴を writer 経由で保存します。
    ///
    /// # Errors
    ///
    /// writer が終了済み、または SQLite 操作に失敗した場合にエラーを返します。
    pub fn record_catalog_update(&self, record: &CatalogUpdateRecord) -> Result<(), StorageError> {
        let record = record.clone();
        self.request(|reply| Command::RecordCatalogUpdate(record, reply))
    }

    /// イベントログを正として session / task projection を再調整します。
    ///
    /// # Errors
    ///
    /// writer が終了済み、または SQLite 操作に失敗した場合にエラーを返します。
    pub fn reconcile(&self) -> Result<ReconcileSummary, StorageError> {
        self.request(Command::Reconcile)
    }

    /// usage ledger へリクエスト単位の行を保存します。既存の request ID は維持します。
    /// 戻り値は新しく挿入した行数です。既存の request ID は置き換えず 0 行になるため、呼び出し側は
    /// 今回のレコードが保存されたかを `records.len()` との比較で確認できます。
    ///
    /// # Errors
    ///
    /// 書き込み停止中、writer が終了済み、または SQLite 操作に失敗した場合にエラーを返します。
    pub fn record_usage_requests(
        &self,
        records: Vec<crate::usage::UsageRequestRecord>,
    ) -> Result<usize, StorageError> {
        if records.is_empty() {
            return Ok(0);
        }
        let runs: Vec<Option<String>> = records.iter().map(|r| r.run_id.clone()).collect();
        let result = self.request(|reply| Command::RecordUsageRequests(records, reply));
        if result.is_ok() {
            self.3.notify_usage(&runs);
        }
        result
    }

    /// run の所属 thread / project を待たずに送ります。キューが満杯なら
    /// 送らずに `false` を返すため、呼び出し側は次の機会に再送できます。
    pub fn try_attribute_usage_runs(
        &self,
        attributions: Vec<crate::usage::RunAttribution>,
    ) -> bool {
        if attributions.is_empty() {
            return true;
        }
        match self.0.try_send(Command::AttributeUsageRuns(attributions)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => false,
            Err(TrySendError::Disconnected(_)) => {
                tracing::warn!("storage writer is closed; dropping usage attribution");
                true
            }
        }
    }

    /// Record a thread the runtime started or branched (ADR 0041). Columns the
    /// host already mirrored are kept; the runtime fills only the ones it left
    /// empty, and `None` never erases a stored value.
    ///
    /// # Errors
    /// Rejects an empty thread ID, SQLite failure or a closed writer. A thread, parent
    /// thread, root run or escalation source deleted by a confirmed retention is refused with
    /// `StorageError::Tombstoned`: nothing may be created under it any more.
    pub fn upsert_thread_runtime(
        &self,
        thread: &crate::threads::ThreadUpsert,
    ) -> Result<(), StorageError> {
        self.request(|reply| {
            Command::UpsertThreads(
                crate::threads::ThreadWriter::Runtime,
                vec![thread.clone()],
                Some(reply),
            )
        })
        .map(|_| ())
    }

    /// Mirror `sidebar.json` thread definitions and wait for the commit. Every
    /// supplied value replaces the stored one; `None` keeps it.
    ///
    /// # Errors
    /// Rejects the whole batch for an empty thread ID; also fails for SQLite failure or
    /// a closed writer. Returns how many definitions were left out because their thread was
    /// deleted by a confirmed retention.
    pub fn upsert_threads_host(
        &self,
        threads: &[crate::threads::ThreadUpsert],
    ) -> Result<usize, StorageError> {
        if threads.is_empty() {
            return Ok(0);
        }
        self.request(|reply| {
            Command::UpsertThreads(
                crate::threads::ThreadWriter::Host,
                threads.to_vec(),
                Some(reply),
            )
        })
    }

    /// Mirror `sidebar.json` thread definitions like [`Self::upsert_threads_host`]
    /// without waiting. Returns `false`, sending nothing, when the queue is full
    /// so the caller can resend on its next tick. Write failures are only logged.
    pub fn try_upsert_threads(&self, threads: Vec<crate::threads::ThreadUpsert>) -> bool {
        if threads.is_empty() {
            return true;
        }
        match self.0.try_send(Command::UpsertThreads(
            crate::threads::ThreadWriter::Host,
            threads,
            None,
        )) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => false,
            Err(TrySendError::Disconnected(_)) => {
                tracing::warn!("storage writer is closed; dropping thread mirror");
                true
            }
        }
    }

    /// メモリ内の保存統計を返します。SQLiteやイベントへの永続化は行いません。
    pub fn statistics(&self) -> Result<StorageStatistics, StorageError> {
        self.request(Command::Statistics)
    }

    /// Delete a bounded amount of confirmed families' rows: at most
    /// `budget.max_transactions` transactions, each bounded in rows and bytes.
    /// Writes nothing when no job is pending.
    ///
    /// # Errors
    /// Fails for a closed writer; a SQLite failure inside a step is reported in
    /// `ReclaimProgress::last_error` and the job resumes from its cursor.
    pub fn reclaim_step(
        &self,
        budget: crate::thread_retention::ReclaimBudget,
    ) -> Result<crate::thread_retention::ReclaimProgress, StorageError> {
        self.request(|reply| Command::ReclaimStep(budget, reply))
    }

    /// Record what happened to a reclaimed family's files. Returns whether the
    /// family's state changed.
    ///
    /// # Errors
    /// Fails for SQLite failure or a closed writer.
    pub fn reclaim_mark_files(
        &self,
        family_key: &str,
        outcome: crate::thread_retention::FilesOutcome,
    ) -> Result<bool, StorageError> {
        self.request(|reply| Command::ReclaimMarkFiles(family_key.to_owned(), outcome, reply))
    }

    /// Record that an artifact meta file is about to be published for the blob
    /// `r.sha256`. The reply is sent after the commit; the caller writes the meta
    /// file only on success, so a blob a published meta names always has a row.
    ///
    /// # Errors
    /// Fails on a SQLite error or a closed writer.
    pub fn record_artifact_ref(
        &self,
        r: crate::artifact_refs::ArtifactRef,
    ) -> Result<(), StorageError> {
        self.request(|reply| Command::RecordArtifactRef(r, reply))
    }

    /// Delete the reference rows of artifacts whose meta file is gone. Returns how
    /// many rows existed.
    ///
    /// # Errors
    /// Fails for SQLite failure or a closed writer.
    pub fn remove_artifact_refs(&self, artifact_ids: &[String]) -> Result<usize, StorageError> {
        self.request(|reply| Command::RemoveArtifactRefs(artifact_ids.to_vec(), reply))
    }

    /// Convert or attribute up to `rows` events that retention needs attributed to
    /// a run (see `Database::retention_backfill_startup`).
    ///
    /// # Errors
    /// Fails for SQLite failure or a closed writer.
    pub fn retention_backfill_step(
        &self,
        rows: usize,
    ) -> Result<crate::BackfillProgress, StorageError> {
        self.request(|reply| Command::RetentionBackfillStep(rows, reply))
    }

    /// 保留中の usage バケットを直ちに永続化します。
    ///
    /// # Errors
    ///
    /// writer が終了済み、または SQLite 操作に失敗した場合にエラーを返します。
    pub fn flush_usage_now(&self) -> Result<(), StorageError> {
        self.request(Command::FlushUsage)
    }

    /// FIFO durability barrier: flush buffered usage and FULL-checkpoint the WAL,
    /// without retention/vacuum maintenance. An incomplete/busy checkpoint is an
    /// error. Stop/join business producers first so no command remains behind
    /// the ACK. The existing writer stays alive for Arm/readback/FailedClosed.
    pub fn barrier(&self) -> Result<(), StorageError> {
        self.request(|reply| Command::Barrier(None, reply))
    }

    /// The regular writer Barrier, qualified for one particular seal attempt.
    /// Callers must observe this ACK before submitting that seal.
    pub fn barrier_for_clean_stop(
        &self,
        permit: &crate::recovery::restart::clean_stop::SealCommit,
    ) -> Result<(), StorageError> {
        self.request(|reply| Command::Barrier(Some(permit.clone()), reply))
    }

    /// Run one maintenance tick: bounded diagnostic retention (30 days; 90 for
    /// escalation audit records), thread start retention and incremental vacuum,
    /// WAL checkpoint, size reevaluation and temp checks.
    ///
    /// # Errors
    ///
    /// writer が終了済み、SQLite 操作、またはデータベース関連ファイルのサイズ取得に
    /// 失敗した場合にエラーを返します。
    pub fn checkpoint_now(&self) -> Result<(), StorageError> {
        self.request(Command::Checkpoint)
    }

    fn request_admission_for(&self, scope: Option<String>) -> Option<Box<dyn MutationAdmission>> {
        self.4.0.get().map(|f| f(scope))
    }

    fn request<T>(&self, command: impl FnOnce(ReplyTx<T>) -> Command) -> Result<T, StorageError> {
        Self::assert_requests_allowed();
        let (reply, result) = mpsc::channel();
        let command = command(reply);
        let admission = admission::scope(&command);
        let mut retention_admission = admission.and_then(|scope| self.request_admission_for(scope));
        let outcome = self
            .0
            .send(command)
            .map_err(|_| StorageError::WriterClosed)
            .and_then(|()| result.recv().map_err(|_| StorageError::WriterClosed))
            .and_then(|r| r);
        Self::retain_failed_admission(&mut retention_admission, &outcome);
        outcome
    }

    fn assert_requests_allowed() {
        #[cfg(any(test, feature = "test-support"))]
        REQUESTS_FORBIDDEN.with(|flag| {
            assert!(
                !flag.get(),
                "synchronous storage request in memory-only scope"
            );
        });
    }

    fn index_request<T>(
        &self,
        command: impl FnOnce(index::ReplySender<T, StorageError>) -> index::IndexCommand,
    ) -> Result<T, StorageError> {
        self.request(|reply| Command::Index(command(reply)))
    }

    fn index_control<T>(
        &self,
        command: impl FnOnce(index::ReplySender<T, RequestFailure>) -> index::IndexCommand,
    ) -> Result<T, RequestFailure> {
        let (reply, result) = mpsc::channel();
        self.0
            .send(Command::Index(command(reply)))
            .map_err(|_| RequestFailure::DatabaseUnavailable)?;
        result
            .recv()
            .map_err(|_| RequestFailure::DatabaseUnavailable)?
    }

    /// Subscribe to changes of the durable pending-reindex retention condition.
    /// Retain the nonblocking callback to remain subscribed. Notifications may
    /// coalesce; consumers must re-read the DB, not infer state from a wakeup.
    pub fn observe_pending_reindex(
        &self,
        observer: &Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), StorageError> {
        self.0
            .send(Command::Index(index::IndexCommand::ObserveRetention(
                Arc::downgrade(observer),
            )))
            .map_err(|_| StorageError::WriterClosed)
    }

    /// Makes this process's writer the long-lived core (or legacy GUI) index
    /// owner: it takes the DB lease when free, renews it, and steps the index
    /// in the background. A one-shot CLI submits a request and, when
    /// the submission elected it, steps in the foreground.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn start_thread_index_owner(&self, owner: IndexOwner) -> Result<LeaseResult, StorageError> {
        let sender = self.0.clone();
        self.index_request(|reply| index::IndexCommand::StartOwner(owner, sender, reply))
    }

    /// Stops the background owner and releases its lease.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn stop_thread_index_owner(&self) -> Result<(), StorageError> {
        self.index_request(index::IndexCommand::StopOwner)
    }

    /// Persists a reindex request with its frozen targets and elects the owner
    /// (ADR 0041 R5): [`Self::begin_thread_index_registration`] and every step of
    /// [`Self::advance_thread_index_registration`] up to the publish, one writer command
    /// each, so the writer serves other commands in between. A caller that needs to stop
    /// or cancel between the steps drives them itself.
    /// All index-control `now_ns` arguments must be Unix-epoch wall-clock nanoseconds (`SystemTime`), matching admission's resampled clock.
    ///
    /// # Errors
    /// `InvalidArguments` before acceptance, `PersistenceUnavailable` /
    /// `DatabaseUnavailable` when the request could not be stored.
    pub fn submit_thread_index_request(
        &self,
        request: &ReindexRequest,
        owner: &IndexOwner,
        now_ns: i64,
        lease_duration_ns: i64,
    ) -> Result<RequestSubmission, RequestFailure> {
        let mut registration = self.begin_thread_index_registration(request, now_ns)?;
        loop {
            match self.advance_thread_index_registration(
                &mut registration,
                owner,
                now_ns,
                lease_duration_ns,
            ) {
                Ok(RegistrationProgress::InProgress) => {}
                Ok(RegistrationProgress::Published(submission)) => return Ok(submission),
                Err(error) => {
                    let _ = self.abort_thread_index_registration(&registration);
                    return Err(error);
                }
            }
        }
    }

    /// Creates the `registering` request of a reindex. It is not observable until the
    /// last step publishes it.
    ///
    /// # Errors
    /// `InvalidArguments` for a malformed request, `PersistenceUnavailable` /
    /// `DatabaseUnavailable` when it could not be stored.
    pub fn begin_thread_index_registration(
        &self,
        request: &ReindexRequest,
        now_ns: i64,
    ) -> Result<Registration, RequestFailure> {
        let request = Box::new(request.clone());
        self.index_control(|reply| index::IndexCommand::BeginRegistration(request, now_ns, reply))
    }

    /// One bounded step of `registration` (one short transaction in the writer). On an
    /// error the registration cannot continue: close it with
    /// [`Self::abort_thread_index_registration`].
    ///
    /// # Errors
    /// `PersistenceUnavailable` / `DatabaseUnavailable` when the step could not run.
    pub fn advance_thread_index_registration(
        &self,
        registration: &mut Registration,
        owner: &IndexOwner,
        now_ns: i64,
        lease_duration_ns: i64,
    ) -> Result<RegistrationProgress, RequestFailure> {
        let current = Box::new(registration.clone());
        let owner = owner.clone();
        let (next, progress) = self.index_control(|reply| {
            index::IndexCommand::AdvanceRegistration(
                current,
                owner,
                now_ns,
                lease_duration_ns,
                reply,
            )
        })?;
        *registration = next;
        Ok(progress)
    }

    /// Closes an unfinished registration `cancelled`. Nothing of the index changes; the
    /// frozen targets only marked runs for re-indexing.
    ///
    /// # Errors
    /// `DatabaseUnavailable` for a closed writer.
    pub fn abort_thread_index_registration(
        &self,
        registration: &Registration,
    ) -> Result<(), RequestFailure> {
        let registration = Box::new(registration.clone());
        self.index_control(|reply| index::IndexCommand::AbortRegistration(registration, reply))
    }

    /// Shared request status, including the current lease holder (if any).
    ///
    /// # Errors
    /// `InvalidArguments` for an unknown id.
    pub fn thread_index_request_status(
        &self,
        request_id: &str,
        now_ns: i64,
    ) -> Result<RequestStatus, RequestFailure> {
        let request_id = request_id.to_owned();
        self.index_control(|reply| index::IndexCommand::Status(request_id, now_ns, reply))
    }

    /// Cancels only this request; shared work for other requests continues.
    ///
    /// # Errors
    /// `InvalidArguments` for an unknown id.
    pub fn cancel_thread_index_request(
        &self,
        request_id: &str,
        now_ns: i64,
    ) -> Result<RequestStatus, RequestFailure> {
        let request_id = request_id.to_owned();
        self.index_control(|reply| index::IndexCommand::Cancel(request_id, now_ns, reply))
    }

    /// Fenced lease election (new epoch for a new owner).
    ///
    /// # Errors
    /// Returns an error when the lease row cannot be written.
    pub fn acquire_thread_index_lease(
        &self,
        owner: &IndexOwner,
        now_ns: i64,
        lease_duration_ns: i64,
    ) -> Result<LeaseResult, RequestFailure> {
        let owner = owner.clone();
        self.index_control(|reply| {
            index::IndexCommand::Acquire(owner, now_ns, lease_duration_ns, reply)
        })
    }

    /// Renews only the exact live lease.
    ///
    /// # Errors
    /// Returns an error when the lease row cannot be written.
    pub fn heartbeat_thread_index_lease(
        &self,
        lease: &IndexLease,
        now_ns: i64,
        lease_duration_ns: i64,
    ) -> Result<LeaseResult, RequestFailure> {
        let lease = lease.clone();
        self.index_control(|reply| {
            index::IndexCommand::Heartbeat(lease, now_ns, lease_duration_ns, reply)
        })
    }

    /// Releases the lease if it is still this epoch's.
    ///
    /// # Errors
    /// Returns an error when the lease row cannot be written.
    pub fn release_thread_index_lease(&self, lease: &IndexLease) -> Result<(), RequestFailure> {
        let lease = lease.clone();
        self.index_control(|reply| index::IndexCommand::Release(lease, reply))
    }

    /// One foreground step of the shared index work (CLI owner).
    ///
    /// # Errors
    /// `UnrecoverableControlFailure` when the step could not run.
    pub fn step_thread_index(
        &self,
        lease: &IndexLease,
        now_ns: i64,
    ) -> Result<IndexStepResult, RequestFailure> {
        let lease = lease.clone();
        let sender = self.0.clone();
        self.index_control(|reply| index::IndexCommand::Step(lease, now_ns, sender, reply))
    }

    /// The shared capacity decision (`capacity_status`) with measured sizes.
    ///
    /// # Errors
    /// Returns an error for a file-size or SQLite failure.
    pub fn thread_index_capacity(&self) -> Result<IndexCapacityStatus, StorageError> {
        self.index_request(index::IndexCommand::Capacity)
    }

    /// Applies index settings in writer order; the new limit is effective from
    /// this point. Raising the limit never revives evicted runs.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn apply_thread_index_settings(
        &self,
        settings: ThreadIndexSettings,
    ) -> Result<IndexSettingsReceipt, StorageError> {
        self.index_request(|reply| index::IndexCommand::ApplySettings(settings, reply))
    }

    /// Diagnostics of the background index job (no index content).
    ///
    /// # Errors
    /// Returns an error for a closed writer.
    pub fn thread_index_job_status(&self) -> Result<ThreadIndexJobStatus, StorageError> {
        self.index_request(index::IndexCommand::JobStatus)
    }

    /// Observe background index steps without polling or sleeping in tests.
    #[cfg(feature = "test-support")]
    pub fn observe_thread_index_for_test(
        &self,
    ) -> Result<mpsc::Receiver<ThreadIndexCounters>, StorageError> {
        let (sender, receiver) = mpsc::channel();
        self.0
            .send(Command::Index(index::IndexCommand::Observe(sender)))
            .map_err(|_| StorageError::WriterClosed)?;
        Ok(receiver)
    }

    /// Freeze wall time at the actual writer/admission boundary in tests.
    #[cfg(feature = "test-support")]
    pub fn set_thread_index_clock_for_test(
        &self,
        clock: std::sync::Arc<std::sync::atomic::AtomicI64>,
    ) -> Result<(), StorageError> {
        self.0
            .send(Command::Index(index::IndexCommand::Clock(clock)))
            .map_err(|_| StorageError::WriterClosed)?;
        self.barrier()
    }

    /// Deliver a heartbeat event; the returned status acknowledges its step.
    #[cfg(feature = "test-support")]
    pub fn tick_thread_index_for_test(&self) -> Result<ThreadIndexJobStatus, StorageError> {
        self.0
            .send(Command::Index(index::IndexCommand::Tick))
            .map_err(|_| StorageError::WriterClosed)?;
        self.thread_index_job_status()
    }

    /// Pause the actual single writer after preceding commands, acknowledge
    /// entry, and resume only on release/drop. No product build contains this.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pause_writer_for_test(
        &self,
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    ) -> Result<(), StorageError> {
        self.0
            .send(Command::Index(index::IndexCommand::Pause {
                entered,
                release,
            }))
            .map_err(|_| StorageError::WriterClosed)
    }

    #[cfg(test)]
    fn block_writer(&self, release: mpsc::Receiver<()>) -> Result<(), StorageError> {
        self.0
            .send(Command::Index(index::IndexCommand::Block(release)))
            .map_err(|_| StorageError::WriterClosed)
    }
}

impl UsageSink for StorageHandle {
    fn submit(&self, buckets: Vec<UsageBucket>) {
        if buckets.is_empty() {
            return;
        }
        match self.0.try_send(Command::Usage(buckets)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                tracing::warn!("storage usage queue is full; dropping metrics")
            }
            Err(TrySendError::Disconnected(_)) => {
                tracing::warn!("storage writer is closed; dropping metrics");
            }
        }
    }
}

impl StorageHandle {
    pub(crate) fn write_handoff_transition(
        &self,
        change: crate::handoffs::HandoffTransition,
    ) -> Result<crate::handoffs::HandoffReceipt, StorageError> {
        self.request(|reply| Command::AdvanceHandoff(change, reply))
    }
}

impl StorageHandle {
    pub(crate) fn retain_failed_admission<T>(
        admission: &mut Option<Box<dyn MutationAdmission>>,
        result: &Result<T, StorageError>,
    ) {
        if let Err(error) = result {
            Self::retain_persistence_failure(admission, error);
        }
    }

    fn retain_persistence_failure(
        admission: &mut Option<Box<dyn MutationAdmission>>,
        error: &StorageError,
    ) {
        if matches!(
            error,
            StorageError::Sqlite(_) | StorageError::Io(_) | StorageError::WriterClosed
        ) && let Some(guard) = admission
        {
            guard.persistence_failed();
        }
    }
}
