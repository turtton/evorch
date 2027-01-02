//! A disposable projection. Drafts and pending commands intentionally live
//! outside this cache so replacing an epoch cannot erase unsent human input.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use workbench_protocol::lane_attention::LaneId;
use workbench_protocol::namespaces::execution::CacheMissNoticeView;
use workbench_protocol::namespaces::{
    ApprovalsEvent, ConversationEvent, ExecutionEvent, LanesEvent, LifecycleEvent, ProjectionEvent,
    QuestionsEvent, WorkspaceEvent, pull_requests::PullRequestsEvent,
};

use super::{composing::Composing, live_compaction::LiveCompactions, tool_activity::LiveTools};
use workbench_protocol::namespaces::conversation::ComposingPreview;
use workbench_protocol::{
    events::{CursorDecision, CursorTracker, EventCursor, EventEnvelope, SnapshotItem, UiEvent},
    ids::{PageCursor, RunId, ThreadId},
    views::*,
};

/// The transcript measurement harness (docs/dev/transcript-bench.md), in no product build.
#[cfg(feature = "transcript-bench")]
#[doc(hidden)]
pub mod bench;
mod revisions;
pub(super) use revisions::{Revision, Rows as RowRevisions, next as next_view_revision};

/// The time one cache kept a run's history ([`Cache::want_run`] to [`Cache::forget_run`]).
/// A read of a run carries it so an answer that outlives that time is not applied to the
/// history of a later one: the run is the same, the history is not. Never issued twice,
/// not even by another cache (a new projection).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RunGeneration(uuid::Uuid);

#[derive(Default, Clone)]
pub struct Cache {
    /// The core's tool sandbox backend, from its status (ADR 0052).
    pub tool_sandbox: Option<workbench_protocol::handshake::ToolSandbox>,
    pub projects: BTreeMap<String, ProjectSummary>,
    pub threads: BTreeMap<String, ThreadSummary>,
    /// The compact list's ordering key, independent of streamed content or the event cursor.
    pub(super) thread_list_revision: Revision,
    pub runs: BTreeMap<String, RunSummary>,
    /// The run's current prompt-cache notice (memory only; a new projection starts empty).
    pub cache_notices: BTreeMap<String, CacheMissNoticeView>,
    pub shell_jobs: super::shell_jobs::JobCatalog,
    /// The output of the jobs the conversation's cards asked for.
    pub shell_tails: super::transcript_shell_output::ShellTails,
    /// The pictures page cards show (see [`super::card_snapshots`]); a clone has none.
    pub card_snapshots: super::card_snapshots::CardBoard,
    /// The handed-on posts of the Discord statuses, which the conversation they were handed to
    /// draws as rows (see [`super::discord_cards`]); filled by the Workspace feature.
    pub discord_cards: super::discord_cards::DiscordCards,
    pub questions: BTreeMap<String, QuestionView>,
    pub approvals: BTreeMap<String, ApprovalView>,
    pub receipts: BTreeMap<String, InputReceipt>,
    /// How the last read of each thread's input receipts ended in this projection.
    receipt_reads: BTreeMap<String, ReceiptRead>,
    pub history: BTreeMap<String, Vec<CommittedMessage>>,
    /// First pages requested in this projection (including failed reads).
    history_asked: std::collections::BTreeSet<String>,
    /// A failed first page can be explicitly retried; a new projection forgets it. It
    /// stays until a page arrives, so a retry in flight is still shown as one.
    history_failed: std::collections::BTreeSet<String>,
    /// First pages sent and not answered yet.
    history_loading: std::collections::BTreeSet<String>,
    pub older: BTreeMap<String, Option<PageCursor>>,
    /// The committed messages of each run a run tab shows, keyed by run. An entry
    /// exists only while a tab wants that run ([`Self::want_run`]).
    pub run_history: BTreeMap<String, Vec<CommittedMessage>>,
    pub run_older: BTreeMap<String, Option<PageCursor>>,
    /// The generation of each kept run's history; exactly the keys of `run_history`.
    run_generations: BTreeMap<String, (RunGeneration, Arc<()>)>,
    /// The wanted runs whose first page could not be read ([`Self::run_failed`]).
    run_failed: std::collections::BTreeSet<String>,
    /// The threads and runs (by id) whose next older page was asked for and is not
    /// answered yet, and those whose ask failed ([`Self::older_asked`]).
    older_loading: std::collections::BTreeSet<String>,
    older_failed: std::collections::BTreeSet<String>,
    /// The older page of each thread read for the thread view ([`Self::read_older_for_roots`]).
    older_for_roots: BTreeMap<String, PageCursor>,
    /// The oldest row a thread's history had read when an older read of it failed and it was
    /// read again from its newest page: the pages in between are read again by themselves
    /// ([`Self::regains`]), so the view gets back what it showed.
    reach: BTreeMap<String, (RunId, workbench_protocol::wire::Sequence)>,
    pub bodies: BTreeMap<String, String>,
    revisions: revisions::Revisions,
    /// Web automatic reads admitted to the action queue in this projection.
    web_bodies_queued: std::collections::BTreeSet<String>,
    /// At least one automatic read was deferred until the receiver frees a slot.
    pub(super) web_body_reads_deferred: bool,
    /// The bodies (by id) whose read failed and have not been read since: not read yet, but
    /// not on their way either ([`Self::body_failed`]).
    body_failed: std::collections::BTreeSet<String>,
    /// The tool calls the core says are running, and those just finished whose committed
    /// rows are not here yet.
    pub live_tools: LiveTools,
    /// The compactions the core says are running, and those that ended without a committed row.
    pub live_compactions: LiveCompactions,
    pub(super) composing: Composing,
    pub approval_inputs: BTreeMap<String, String>,
    /// The lane reports read for each question group, by group ID. A slow answer lands under
    /// its own group, never under the group selected when it arrives.
    pub question_contexts: BTreeMap<String, QuestionContext>,
    /// Where unanswered questions of an earlier version are stuck (read once per projection).
    pub legacy_questions: Option<LegacyQuestions>,
    /// The questions of a replaced group, read once a projection when the cache does not hold
    /// them, so that its drafts can be shown beside the options they were chosen from.
    pub old_questions: BTreeMap<String, OldQuestions>,
    /// What the events of this projection say may have changed a question group's context.
    pub changes: ChangeLog,
    cursor: Option<CursorTracker>,
}

/// The latest change the delivered events named, by thread and by lane. It lives as long as
/// the cache: a new projection starts over and every context is read again.
#[derive(Debug, Clone, Default)]
pub struct ChangeLog {
    seq: u64,
    threads: BTreeMap<ThreadId, u64>,
    lanes: BTreeMap<LaneId, u64>,
}

impl ChangeLog {
    /// The number of the latest change recorded.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Whether one of `threads` or `lanes` changed after the change numbered `since`.
    pub fn changed_since(
        &self,
        since: u64,
        threads: &BTreeSet<ThreadId>,
        lanes: &BTreeSet<LaneId>,
    ) -> bool {
        threads
            .iter()
            .any(|thread| self.threads.get(thread).is_some_and(|at| *at > since))
            || lanes
                .iter()
                .any(|lane| self.lanes.get(lane).is_some_and(|at| *at > since))
    }

    fn record(&mut self, event: &UiEvent, context_only: bool) {
        let thread = match event {
            UiEvent::Lanes(LanesEvent::LaneChanged { lane, .. }) => {
                self.seq += 1;
                self.lanes.insert(lane.lane_id.clone(), self.seq);
                &lane.thread_id
            }
            UiEvent::PullRequests(PullRequestsEvent::PullRequestChanged { thread, .. })
            | UiEvent::Execution(ExecutionEvent::ConversationPlanChanged { thread, .. }) => {
                self.seq += 1;
                thread
            }
            UiEvent::Execution(ExecutionEvent::RunChanged { run }) if !context_only => {
                self.seq += 1;
                &run.thread
            }
            UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) => {
                self.seq += 1;
                &thread.id
            }
            _ => return,
        };
        self.threads.insert(thread.clone(), self.seq);
    }
}

/// What the read of a question group's context found. A group without reports is `Loaded`
/// with none; only a read that failed is `Failed`. `request` numbers the read it answers, so
/// that an earlier read's answer never replaces a later one's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionContext {
    Loaded {
        request: u64,
        context: Box<workbench_protocol::views::QuestionGroupContextView>,
    },
    Failed {
        request: u64,
        reason: String,
    },
}

impl QuestionContext {
    pub fn request(&self) -> u64 {
        match self {
            Self::Loaded { request, .. } | Self::Failed { request, .. } => *request,
        }
    }

    pub fn loaded(&self) -> Option<&workbench_protocol::views::QuestionGroupContextView> {
        match self {
            Self::Loaded { context, .. } => Some(context),
            Self::Failed { .. } => None,
        }
    }
}

/// What the read of a replaced group's questions found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OldQuestions {
    Loaded(Vec<QuestionView>),
    Failed(String),
}

/// What the read of the unreadable pending questions of the old format found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyQuestions {
    Loaded(Vec<workbench_protocol::views::LegacyPendingQuestionsEntry>),
    Failed(String),
}

/// How the read of a thread's input receipts ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptRead {
    /// Every page was read.
    Loaded,
    /// A read is on its way (a retry).
    Loading,
    /// A page could not be read, so the list may be incomplete.
    Failed(String),
}

impl Cache {
    /// Takes a receipt the core reported, by query or by event. An input that reached a
    /// final state never goes back to `Accepted`: a read that raced with the event of its
    /// acceptance must not bring the old state back.
    pub fn merge_receipt(&mut self, receipt: InputReceipt) {
        let id = receipt.submission_id.as_str();
        if receipt.state == InputReceiptState::Accepted
            && self
                .receipts
                .get(id)
                .is_some_and(|known| known.state != InputReceiptState::Accepted)
        {
            return;
        }
        self.receipts.insert(id.to_owned(), receipt);
    }

    /// The read of `thread`'s receipts ended; `Err` carries why it did not finish.
    pub fn receipts_read(&mut self, thread: &str, result: Result<(), String>) {
        self.receipt_reads.insert(
            thread.to_owned(),
            match result {
                Ok(()) => ReceiptRead::Loaded,
                Err(reason) => ReceiptRead::Failed(reason),
            },
        );
    }

    pub fn receipts_loading(&mut self, thread: &str) {
        self.receipt_reads
            .insert(thread.to_owned(), ReceiptRead::Loading);
    }

    pub fn receipt_read(&self, thread: &str) -> Option<&ReceiptRead> {
        self.receipt_reads.get(thread)
    }

    fn observe_shell_job(
        &mut self,
        job: workbench_protocol::namespaces::execution::shell::ShellJobView,
    ) {
        self.shell_jobs.insert(job);
        self.shell_tails.retain(&self.shell_jobs);
    }

    /// The read of a job's output is about to be sent; false when it was asked already.
    pub fn shell_output_begin(&mut self, key: &super::transcript_shell_output::TailKey) -> bool {
        self.shell_tails.begin(&self.shell_jobs, key)
    }

    pub fn want_history(&self, thread: &str) -> bool {
        !self.history_asked.contains(thread)
    }

    /// The first page was sent. An earlier failure stays on record until a page arrives,
    /// so the retry in flight is told from an empty conversation.
    pub fn history_requested(&mut self, thread: &str) {
        self.history_asked.insert(thread.into());
        self.history_loading.insert(thread.into());
    }

    /// For a fixture whose first page is already read: asked, with no answer to wait for.
    pub fn history_asked(&mut self, thread: &str) {
        self.history_asked.insert(thread.into());
    }
    pub fn history_failed(&mut self, thread: &str) {
        self.history_asked.insert(thread.into());
        self.history_loading.remove(thread);
        self.history_failed.insert(thread.into());
    }

    /// Whether the first page was sent and has no answer yet.
    pub fn history_loading(&self, thread: &str) -> bool {
        self.history_loading.contains(thread)
    }

    pub fn history_read_failed(&self, thread: &str) -> bool {
        self.history_failed.contains(thread)
    }

    pub fn history_not_asked(&mut self, thread: &str) {
        self.history_asked.remove(thread);
        self.history_loading.remove(thread);
    }

    pub fn snapshot(&mut self, item: SnapshotItem) {
        match item {
            SnapshotItem::CoreStatus(status) => self.tool_sandbox = Some(status.tool_sandbox),
            SnapshotItem::ToolActivity(tool) => self.live_tools.start_from_snapshot(tool),
            SnapshotItem::Compaction(compaction) => self.observe_compaction(compaction, true),
            SnapshotItem::ShellJob(job) => self.observe_shell_job(job),
            SnapshotItem::Project(p) => {
                self.projects.insert(p.id.to_string(), p);
            }
            SnapshotItem::Thread(t) => {
                self.put_thread(t);
            }
            SnapshotItem::Run(r) => {
                self.runs.insert(r.id.to_string(), r);
            }
            SnapshotItem::Question(q) => {
                self.questions.insert(q.id.to_string(), q);
            }
            SnapshotItem::Approval(a) => {
                self.approvals.insert(a.id.to_string(), a);
            }
        }
    }

    fn put_thread(&mut self, thread: ThreadSummary) {
        let entry = self.threads.entry(thread.id.to_string());
        let moved = match entry {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(thread);
                true
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let before = entry.insert(thread);
                let after = entry.get();
                before.project != after.project
                    || before.updated_at != after.updated_at
                    || before.archived != after.archived
            }
        };
        if moved {
            self.thread_list_revision = next_view_revision();
        }
    }

    pub fn at(&mut self, cursor: EventCursor) {
        self.cursor = Some(CursorTracker::new(cursor));
    }

    pub fn cursor(&self) -> Option<EventCursor> {
        self.cursor.as_ref().map(CursorTracker::last)
    }

    /// Replaces a run's display-only preview. Also used by the visual fixture.
    pub fn replace_composing(
        &mut self,
        thread: ThreadId,
        run: RunId,
        preview: Option<ComposingPreview>,
    ) {
        self.composing.replace(thread, run, preview);
    }

    /// Everything the run shows while it generates: none once every part has been taken over.
    pub fn composing_preview(&self, thread: &ThreadId, run: &RunId) -> Option<&ComposingPreview> {
        self.composing.preview(thread, run)
    }

    /// The reply text of the preview alone; it says nothing of its reasoning or calls.
    pub fn composing_text(&self, thread: &ThreadId, run: &RunId) -> Option<&str> {
        self.composing_preview(thread, run)
            .and_then(|preview| preview.text.as_deref())
    }

    /// False means this projection cannot be continued and needs a fresh cut.
    pub fn event(&mut self, envelope: EventEnvelope) -> bool {
        self.event_delivering(envelope, |_, _| {})
    }

    /// Like [`Self::event`], and hands a delivered (not duplicate) event to
    /// `deliver` too, so the features (`features/`) see each event exactly
    /// once and in the order the cache does.
    pub fn event_delivering(
        &mut self,
        envelope: EventEnvelope,
        deliver: impl FnOnce(&UiEvent, bool),
    ) -> bool {
        self.event_delivering_with(envelope, deliver, None)
    }

    /// [`Self::event_delivering`] for the events of one run: with `rows`, the committed rows
    /// are found by position instead of by a search of the whole history, which a run of
    /// hundreds of new rows over a long history would repeat for every row. The outcome is
    /// the same as without it.
    pub(super) fn event_delivering_with(
        &mut self,
        envelope: EventEnvelope,
        deliver: impl FnOnce(&UiEvent, bool),
        rows: Option<&mut RowPositions>,
    ) -> bool {
        if envelope.event.ends_subscription() {
            self.composing.clear();
            return false;
        }
        let Some(cursor) = &mut self.cursor else {
            self.composing.clear();
            return false;
        };
        match cursor.observe(envelope.cursor) {
            CursorDecision::Duplicate => return true,
            CursorDecision::Deliver => {}
            CursorDecision::EpochMismatch => {
                self.composing.clear();
                return false;
            }
        }
        let context_only = match &envelope.event {
            UiEvent::Execution(ExecutionEvent::RunChanged { run }) => {
                self.runs.get(run.id.as_str()).is_some_and(|old| {
                    old.context != run.context
                        && *old
                            == RunSummary {
                                context: old.context,
                                revision: old.revision,
                                ..run.clone()
                            }
                })
            }
            _ => false,
        };
        deliver(&envelope.event, context_only);
        self.changes.record(&envelope.event, context_only);
        match envelope.event {
            UiEvent::Lifecycle(LifecycleEvent::CoreStatusChanged { status }) => {
                self.tool_sandbox = Some(status.tool_sandbox);
            }
            UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) => {
                self.put_thread(thread);
            }
            UiEvent::Execution(ExecutionEvent::ShellJobChanged { job }) => {
                self.observe_shell_job(job)
            }
            UiEvent::Execution(ExecutionEvent::ShellJobOutput {
                thread,
                run,
                job_uid,
                offset,
                chunk,
            }) => self
                .shell_tails
                .append(&(thread, run, job_uid), offset, &chunk),
            UiEvent::Execution(ExecutionEvent::RunChanged { run }) => {
                self.runs.insert(run.id.to_string(), run);
            }
            UiEvent::Execution(ExecutionEvent::CacheMissChanged { run, notice, .. }) => {
                match notice {
                    Some(notice) => self.cache_notices.insert(run.to_string(), notice),
                    None => self.cache_notices.remove(run.as_str()),
                };
            }
            UiEvent::Execution(ExecutionEvent::ToolStarted { tool }) => {
                self.composing
                    .retire_tool(&tool.thread, &tool.run, &tool.call_id);
                // A start that comes after its row was committed must not bring the card back.
                if !self.has_committed_call(tool.thread.as_str(), tool.run.as_str(), &tool.call_id)
                {
                    self.live_tools.start(tool);
                }
            }
            UiEvent::Execution(ExecutionEvent::ToolFinished {
                run,
                call_id,
                status,
                duration_ms,
                ..
            }) => self
                .live_tools
                .finish(run.as_str(), &call_id, status, duration_ms),
            UiEvent::Conversation(ConversationEvent::CompactionChanged(compaction)) => {
                self.observe_compaction(compaction, false);
            }
            UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
                self.questions.insert(question.id.to_string(), question);
            }
            UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) => {
                self.approval_inputs.remove(approval.id.as_str());
                self.approvals.insert(approval.id.to_string(), approval);
            }
            UiEvent::Conversation(ConversationEvent::InputReceiptChanged { receipt }) => {
                self.merge_receipt(receipt);
            }
            UiEvent::Conversation(ConversationEvent::ComposingChanged {
                thread,
                run,
                preview,
            }) => {
                self.replace_composing(thread, run, preview);
            }
            UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                self.commit_message(message, rows);
            }
            UiEvent::Projection(ProjectionEvent::ResyncRequired { .. })
            | UiEvent::Projection(ProjectionEvent::SubscriptionClosed { .. }) => unreachable!(),
            // Events of a namespace a feature owns (and later events of the
            // namespaces above) are applied by the feature, not by this cache.
            #[allow(unreachable_patterns)]
            _ => {}
        }
        true
    }

    /// A committed row reported by event: it replaces the live parts it stands for, then
    /// takes its place in the history of its thread and, when kept, of its run.
    fn commit_message(&mut self, message: CommittedMessage, mut rows: Option<&mut RowPositions>) {
        // A reply a client already holds (a replay, a page read before) is not a new
        // one: it must not end what a compaction left.
        if message.role == MessageRole::Assistant {
            let held = match rows.as_deref_mut() {
                Some(rows) => rows.holds(self, &message),
                None => self.has_committed_row(message.thread.as_str(), &message),
            };
            if !held {
                self.live_compactions.reply_committed(message.run.as_str());
            }
        }
        match (message.role, &message.tool) {
            (MessageRole::Assistant, _) => {
                self.composing.retire_text(&message.thread, &message.run)
            }
            (MessageRole::Reasoning, _) => self
                .composing
                .retire_reasoning(&message.thread, &message.run),
            (MessageRole::Tool, Some(tool)) => {
                self.composing
                    .retire_tool(&message.thread, &message.run, &tool.call_id)
            }
            _ => {}
        }
        self.live_tools_committed(std::iter::once(&message));
        let thread = message.thread.as_str();
        update_revision(&mut self.revisions.threads, thread, &message);
        let run = message.run.as_str();
        if self.run_history.contains_key(run) {
            update_revision(&mut self.revisions.runs, run, &message);
        }
        match rows {
            Some(rows) => rows.upsert(self, message),
            None => {
                if let Some(messages) = self.run_history.get_mut(message.run.as_str()) {
                    upsert(messages, message.clone());
                }
                upsert(
                    self.history.entry(message.thread.to_string()).or_default(),
                    message,
                );
            }
        }
    }

    /// Whether the committed row of this call is kept, in the thread's history or the run's.
    pub(super) fn has_committed_call(&self, thread: &str, run: &str, call_id: &str) -> bool {
        let is_call = |m: &CommittedMessage| {
            m.run.as_str() == run && m.tool.as_ref().is_some_and(|tool| tool.call_id == call_id)
        };
        self.history
            .get(thread)
            .is_some_and(|rows| rows.iter().any(is_call))
            || self
                .run_history
                .get(run)
                .is_some_and(|rows| rows.iter().any(is_call))
    }

    /// A compaction the core reports. One whose committed row is kept is not drawn live: the
    /// row came first (a history page can be read before the event), and it is the record.
    fn observe_compaction(
        &mut self,
        compaction: workbench_protocol::namespaces::conversation::CompactionLiveView,
        from_snapshot: bool,
    ) {
        if !self.has_committed_compaction(
            compaction.thread.as_str(),
            compaction.run.as_str(),
            &compaction.operation,
        ) {
            self.live_compactions.observe(compaction, from_snapshot);
        }
    }

    /// Whether the thread's history or the run's keeps this row.
    fn has_committed_row(&self, thread: &str, message: &CommittedMessage) -> bool {
        let same = |m: &CommittedMessage| m.run == message.run && m.index == message.index;
        self.history
            .get(thread)
            .is_some_and(|rows| rows.iter().any(same))
            || self
                .run_history
                .get(message.run.as_str())
                .is_some_and(|rows| rows.iter().any(same))
    }

    /// Whether the committed row of this compaction is kept, in the thread's history or the run's.
    pub(super) fn has_committed_compaction(
        &self,
        thread: &str,
        run: &str,
        operation: &str,
    ) -> bool {
        let is_it = |m: &CommittedMessage| {
            m.run.as_str() == run
                && m.compaction
                    .as_ref()
                    .is_some_and(|c| c.operation.as_deref() == Some(operation))
        };
        self.history
            .get(thread)
            .is_some_and(|rows| rows.iter().any(is_it))
            || self
                .run_history
                .get(run)
                .is_some_and(|rows| rows.iter().any(is_it))
    }

    /// The calls of these committed rows are recorded: the rows replace the live cards.
    fn live_tools_committed<'a>(&mut self, rows: impl IntoIterator<Item = &'a CommittedMessage>) {
        for message in rows {
            if let Some(tool) = &message.tool {
                self.live_tools
                    .committed(message.run.as_str(), &tool.call_id);
            }
            if let Some(operation) = message
                .compaction
                .as_ref()
                .and_then(|compaction| compaction.operation.as_deref())
            {
                self.live_compactions
                    .committed(message.run.as_str(), operation);
            }
        }
    }

    /// Keep the history of `run` from now on. True when it was not kept yet, so
    /// its first page has to be asked for.
    pub fn want_run(&mut self, run: &str) -> bool {
        if self.run_history.contains_key(run) {
            return false;
        }
        self.run_history.insert(run.into(), Vec::new());
        self.run_older.insert(run.into(), None);
        self.run_generations.insert(
            run.into(),
            (RunGeneration(uuid::Uuid::new_v4()), Arc::new(())),
        );
        true
    }

    /// The generation of the history kept for `run`; none when it is not kept.
    pub fn run_generation(&self, run: &str) -> Option<RunGeneration> {
        self.run_generations
            .get(run)
            .map(|(generation, _)| *generation)
    }

    /// Layout caches may observe the tab's lifetime without keeping its history alive.
    pub(super) fn run_layout_lease(&self, run: &str) -> Option<(RunGeneration, Weak<()>)> {
        let (generation, lifetime) = self.run_generations.get(run)?;
        Some((*generation, Arc::downgrade(lifetime)))
    }

    /// Whether `generation` is the one the history kept for `run` has now.
    pub fn run_is_current(&self, run: &str, generation: RunGeneration) -> bool {
        self.run_generation(run) == Some(generation)
    }

    pub fn forget_run(&mut self, run: &str) {
        self.run_history.remove(run);
        self.revisions.runs.remove(run);
        self.run_older.remove(run);
        self.run_generations.remove(run);
        self.run_failed.remove(run);
        self.older_loading.remove(run);
        self.older_failed.remove(run);
    }

    /// The next older page of a thread, or of a run when `id` is one, was asked for.
    /// Until it is answered or fails, no second ask is made.
    pub fn older_asked(&mut self, id: &str) {
        self.older_failed.remove(id);
        self.older_loading.insert(id.into());
    }

    pub fn older_loading(&self, id: &str) -> bool {
        self.older_loading.contains(id)
    }

    /// The ask was not sent after all, so the next frame may make it again.
    pub fn older_not_asked(&mut self, id: &str) {
        self.older_loading.remove(id);
    }

    /// The ask failed. It is made again when the person retries, not every frame. The
    /// answer of a run that was forgotten meanwhile is dropped.
    pub fn older_failed(&mut self, id: &str) {
        self.older_loading.remove(id);
        if self.history.contains_key(id) || self.run_history.contains_key(id) {
            self.older_failed.insert(id.into());
        }
    }

    pub fn older_read_failed(&self, id: &str) -> bool {
        self.older_failed.contains(id)
    }

    /// The body `id` is read.
    pub fn body_read(&mut self, id: &str, text: String) {
        self.body_failed.remove(id);
        self.bodies.insert(id.into(), text);
        self.revisions.body_read(id);
    }

    pub(super) fn body_revision(&self, id: &str) -> Option<Revision> {
        self.revisions.body(id)
    }

    pub(super) fn thread_revisions(&self, thread: &str) -> Option<&RowRevisions> {
        self.revisions.threads.get(thread)
    }

    pub(super) fn run_revisions(&self, run: &str) -> Option<&RowRevisions> {
        self.revisions.runs.get(run)
    }

    #[cfg(test)]
    pub(super) fn seed_history(&mut self, thread: &str, rows: Vec<CommittedMessage>) {
        self.revisions
            .threads
            .entry(thread.into())
            .or_default()
            .replace(&rows);
        self.history.insert(thread.into(), rows);
    }

    /// The read of the body `id` failed. It is read again when the person retries.
    pub fn body_failed(&mut self, id: &str) {
        self.body_failed.insert(id.into());
    }

    /// A read of the body `id` that failed is made again: it is on its way once more.
    pub fn body_retrying(&mut self, id: &str) {
        self.body_failed.remove(id);
    }

    /// The body `id` is on its way: asked for, and neither read nor failed.
    pub fn body_in_flight(&self, id: &str) -> bool {
        !self.bodies.contains_key(id) && !self.body_failed.contains(id)
    }

    pub(super) fn wants_web_body(&self, id: &str) -> bool {
        self.body_in_flight(id) && !self.web_bodies_queued.contains(id)
    }

    pub(super) fn web_body_queued(&mut self, id: String) {
        self.web_bodies_queued.insert(id);
    }

    /// The first page of a wanted `run` could not be read. Its tab offers to read it
    /// again rather than [`Self::want_run`] asking every frame for what keeps failing.
    pub fn run_failed(&mut self, run: &str) {
        if self.run_history.contains_key(run) {
            self.run_failed.insert(run.into());
            // A newest page read again for a failed older read failed too: that older read
            // is still to be retried.
            if self.older_loading.remove(run) && matches!(self.run_older.get(run), Some(Some(_))) {
                self.older_failed.insert(run.into());
            }
        }
    }

    pub fn run_read_failed(&self, run: &str) -> bool {
        self.run_failed.contains(run)
    }

    /// A message the thread view shows: a root run's, or one of a run the cache does not
    /// know. A subagent's messages show only in its own run tab.
    pub fn shows_in_thread(&self, message: &CommittedMessage) -> bool {
        self.runs
            .get(message.run.as_str())
            .is_none_or(|run| run.parent_run.is_none())
    }

    /// The thread's history is read in pages of all its runs, so a page can hold only
    /// subagent messages, which the thread view does not show. True when the next older
    /// page is to be asked for so the view shows a root's message: no kept message
    /// shows, an older page exists, and it was not asked for yet.
    pub fn read_older_for_roots(&mut self, thread: &str) -> bool {
        if self.older_read_failed(thread) {
            return false;
        }
        let Some(Some(cursor)) = self.older.get(thread) else {
            return false;
        };
        let shown = self
            .history
            .get(thread)
            .into_iter()
            .flatten()
            .any(|message| self.shows_in_thread(message));
        if shown || self.older_for_roots.get(thread) == Some(cursor) {
            return false;
        }
        self.older_for_roots.insert(thread.into(), cursor.clone());
        true
    }

    /// Whether the history of `thread`, read again from its newest page after an older read
    /// failed, is still being read back: to the oldest row it held, and then one older page
    /// beyond it, the one whose read had failed. The next older page may be asked for.
    pub fn regains(&self, thread: &str) -> bool {
        self.reach.contains_key(thread)
            && matches!(self.older.get(thread), Some(Some(_)))
            && !self.older_loading(thread)
            && !self.older_read_failed(thread)
    }

    fn holds(
        &self,
        thread: &str,
        (run, index): &(RunId, workbench_protocol::wire::Sequence),
    ) -> bool {
        self.history
            .get(thread)
            .into_iter()
            .flatten()
            .any(|message| &message.run == run && message.index == *index)
    }

    pub fn history_page(&mut self, thread: &str, page: Page<CommittedMessage>, older: bool) {
        if !older && self.older_failed.contains(thread) {
            let reached = self
                .reach
                .get(thread)
                .is_none_or(|target| self.holds(thread, target));
            let kept = self.history.get(thread).and_then(|rows| rows.first());
            if reached && let Some(first) = kept {
                self.reach
                    .insert(thread.into(), (first.run.clone(), first.index));
            }
        }
        // The page read once the oldest row held before is back ends the reading back, as
        // does the end of the history.
        let beyond = older
            && self
                .reach
                .get(thread)
                .is_some_and(|target| self.holds(thread, target));
        if beyond || page.next_cursor.is_none() {
            self.reach.remove(thread);
        }
        if !older {
            self.history_asked.insert(thread.into());
            self.history_loading.remove(thread);
            self.history_failed.remove(thread);
        }
        if older {
            self.older_loading.remove(thread);
        } else {
            self.older_for_roots.remove(thread);
            self.older_failed.remove(thread);
        }
        self.live_tools_committed(&page.items);
        revise_page(&mut self.revisions.threads, thread, &page.items, older);
        merge(
            self.history.entry(thread.into()).or_default(),
            page.items,
            older,
        );
        self.older.insert(thread.into(), page.next_cursor);
    }

    /// The rows of a thread read again from its newest page back to the oldest row it kept,
    /// with the cursor that the oldest of those pages returned. They replace the kept rows
    /// and cursor together: a cursor kept from before the read belongs to another snapshot.
    /// Rows that arrived by event while it was read, after the last one read, stay.
    pub fn history_replaced(
        &mut self,
        thread: &str,
        rows: Vec<CommittedMessage>,
        next_cursor: Option<PageCursor>,
    ) {
        self.replace_history(thread, rows, next_cursor, with_newer_rows);
    }

    /// [`Self::history_replaced`] after a delivery renumbered the rows: no kept row stands for
    /// the row that now has its index, so only a row newer than everything read stays.
    pub fn history_renumbered(
        &mut self,
        thread: &str,
        rows: Vec<CommittedMessage>,
        next_cursor: Option<PageCursor>,
    ) {
        self.replace_history(thread, rows, next_cursor, with_rows_after);
    }

    fn replace_history(
        &mut self,
        thread: &str,
        rows: Vec<CommittedMessage>,
        next_cursor: Option<PageCursor>,
        newer: fn(Vec<CommittedMessage>, &[CommittedMessage]) -> Vec<CommittedMessage>,
    ) {
        self.history_asked.insert(thread.into());
        self.history_loading.remove(thread);
        self.history_failed.remove(thread);
        self.older_failed.remove(thread);
        self.older_for_roots.remove(thread);
        self.reach.remove(thread);
        self.live_tools_committed(&rows);
        let kept = self.history.entry(thread.into()).or_default();
        *kept = newer(rows, kept);
        self.revisions
            .threads
            .entry(thread.into())
            .or_default()
            .replace(kept);
        self.older.insert(thread.into(), next_cursor);
    }

    /// [`Self::history_replaced`] for one run's kept history.
    pub fn run_history_replaced(
        &mut self,
        run: &str,
        rows: Vec<CommittedMessage>,
        next_cursor: Option<PageCursor>,
    ) {
        self.replace_run_history(run, rows, next_cursor, with_newer_rows);
    }

    /// [`Self::history_renumbered`] for one run's kept history.
    pub fn run_history_renumbered(
        &mut self,
        run: &str,
        rows: Vec<CommittedMessage>,
        next_cursor: Option<PageCursor>,
    ) {
        self.replace_run_history(run, rows, next_cursor, with_rows_after);
    }

    fn replace_run_history(
        &mut self,
        run: &str,
        rows: Vec<CommittedMessage>,
        next_cursor: Option<PageCursor>,
        newer: fn(Vec<CommittedMessage>, &[CommittedMessage]) -> Vec<CommittedMessage>,
    ) {
        let Some(kept) = self.run_history.get_mut(run) else {
            return;
        };
        *kept = newer(rows.clone(), kept);
        self.revisions
            .runs
            .entry(run.into())
            .or_default()
            .replace(kept);
        self.live_tools_committed(&rows);
        self.run_older.insert(run.into(), next_cursor);
        self.run_failed.remove(run);
        self.older_failed.remove(run);
    }

    /// A page of one run's history, dropped once no tab wants that run any more.
    pub fn run_history_page(&mut self, run: &str, page: Page<CommittedMessage>, older: bool) {
        let Some(existing) = self.run_history.get_mut(run) else {
            return;
        };
        let rows = page.items.clone();
        revise_page(&mut self.revisions.runs, run, &rows, older);
        merge(existing, page.items, older);
        self.live_tools_committed(&rows);
        self.run_older.insert(run.into(), page.next_cursor);
        if older {
            self.older_loading.remove(run);
        } else {
            self.run_failed.remove(run);
            self.older_failed.remove(run);
            self.older_loading.remove(run);
        }
    }
}

fn update_revision(
    histories: &mut std::collections::HashMap<String, RowRevisions>,
    id: &str,
    row: &CommittedMessage,
) {
    if let Some(revisions) = histories.get_mut(id) {
        revisions.update(row);
    } else {
        histories.entry(id.to_owned()).or_default().update(row);
    }
}

fn revise_page(
    histories: &mut std::collections::HashMap<String, RowRevisions>,
    id: &str,
    rows: &[CommittedMessage],
    older: bool,
) {
    let revisions = histories.entry(id.to_owned()).or_default();
    if older {
        for row in rows {
            revisions.update(row);
        }
    } else {
        revisions.replace(rows);
    }
}

/// Where the rows of the histories one run of events touches are, found once and kept up to
/// date as rows are added or replaced, so that each row costs a lookup, not a search.
#[derive(Default)]
pub(super) struct RowPositions {
    threads: std::collections::HashMap<String, Positions>,
    runs: std::collections::HashMap<String, Positions>,
}

/// The first position of each row of one history by its index, with the rows that share an
/// index (those of another run in a branch's history) chained behind it.
struct Positions {
    head: std::collections::HashMap<u64, usize>,
    next: Vec<usize>,
}

const NO_ROW: usize = usize::MAX;

impl Positions {
    fn of(rows: &[CommittedMessage]) -> Self {
        let mut positions = Self {
            head: std::collections::HashMap::with_capacity(rows.len()),
            next: vec![NO_ROW; rows.len()],
        };
        for (at, row) in rows.iter().enumerate().rev() {
            if let Some(later) = positions.head.insert(row.index.get(), at) {
                positions.next[at] = later;
            }
        }
        positions
    }

    fn find(&self, rows: &[CommittedMessage], message: &CommittedMessage) -> Option<usize> {
        let mut at = *self.head.get(&message.index.get())?;
        while at != NO_ROW {
            if rows[at].run == message.run {
                return Some(at);
            }
            at = self.next[at];
        }
        None
    }

    /// `rows` just got a row at its end.
    fn pushed(&mut self, rows: &[CommittedMessage]) {
        let at = rows.len() - 1;
        self.next.push(NO_ROW);
        if let Some(other) = self.head.insert(rows[at].index.get(), at) {
            self.next[at] = other;
        }
    }
}

impl RowPositions {
    /// Whether the thread's history or the run's keeps this row.
    fn holds(&mut self, cache: &Cache, message: &CommittedMessage) -> bool {
        let thread = message.thread.as_str();
        let in_thread = cache.history.get(thread).is_some_and(|rows| {
            self.threads
                .entry(thread.to_owned())
                .or_insert_with(|| Positions::of(rows))
                .find(rows, message)
                .is_some()
        });
        in_thread
            || cache
                .run_history
                .get(message.run.as_str())
                .is_some_and(|rows| {
                    self.runs
                        .entry(message.run.to_string())
                        .or_insert_with(|| Positions::of(rows))
                        .find(rows, message)
                        .is_some()
                })
    }

    /// The row replaces the one it stands for, or is added, in the thread's history and in
    /// the run's when it is kept.
    fn upsert(&mut self, cache: &mut Cache, message: CommittedMessage) {
        if let Some(rows) = cache.run_history.get_mut(message.run.as_str()) {
            let positions = self
                .runs
                .entry(message.run.to_string())
                .or_insert_with(|| Positions::of(rows));
            Self::place(positions, rows, message.clone());
        }
        let rows = cache.history.entry(message.thread.to_string()).or_default();
        let positions = self
            .threads
            .entry(message.thread.to_string())
            .or_insert_with(|| Positions::of(rows));
        Self::place(positions, rows, message);
    }

    fn place(
        positions: &mut Positions,
        rows: &mut Vec<CommittedMessage>,
        message: CommittedMessage,
    ) {
        match positions.find(rows, &message) {
            Some(at) => rows[at] = message,
            None => {
                rows.push(message);
                positions.pushed(rows);
            }
        }
    }
}

fn upsert(messages: &mut Vec<CommittedMessage>, message: CommittedMessage) {
    if let Some(existing) = messages
        .iter_mut()
        .find(|m| m.run == message.run && m.index == message.index)
    {
        *existing = message;
    } else {
        messages.push(message);
    }
}

/// The rows of a read chain, then the kept rows that follow its last row and are not in it:
/// what arrived by event while the chain was read.
fn with_newer_rows(
    mut rows: Vec<CommittedMessage>,
    kept: &[CommittedMessage],
) -> Vec<CommittedMessage> {
    if let Some(last) = rows.last()
        && let Some(at) = kept
            .iter()
            .position(|m| m.run == last.run && m.index == last.index)
    {
        let newer: Vec<_> = kept[at + 1..]
            .iter()
            .filter(|m| !messages_key_in_page(m, &rows))
            .cloned()
            .collect();
        rows.extend(newer);
    }
    rows
}

/// The rows of a read chain, then the kept rows that are newer than all of it: what arrived by
/// event after the read, in the numbering the read already has. A kept row that has an index
/// the chain also has, or a smaller one, is from before the renumbering and is dropped.
fn with_rows_after(
    mut rows: Vec<CommittedMessage>,
    kept: &[CommittedMessage],
) -> Vec<CommittedMessage> {
    let mut newest = std::collections::HashMap::<&str, u64>::new();
    for row in &rows {
        let at = newest.entry(row.run.as_str()).or_default();
        *at = (*at).max(row.index.get());
    }
    let newer: Vec<_> = kept
        .iter()
        .filter(|m| {
            newest
                .get(m.run.as_str())
                .is_none_or(|at| m.index.get() > *at)
        })
        .cloned()
        .collect();
    rows.extend(newer);
    rows
}

/// A newest page replaces what is kept; an older page goes in front of it.
fn merge(existing: &mut Vec<CommittedMessage>, page: Vec<CommittedMessage>, older: bool) {
    let mut messages = page;
    let remaining = existing
        .iter()
        .filter(|_| older)
        .filter(|old| !messages_key_in_page(old, &messages))
        .cloned()
        .collect::<Vec<_>>();
    messages.extend(remaining);
    *existing = messages;
}

fn messages_key_in_page(message: &CommittedMessage, page: &[CommittedMessage]) -> bool {
    page.iter()
        .any(|m| m.run == message.run && m.index == message.index)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: a body that is asked for
    // When: its read fails, is tried again, and succeeds
    // Then: it is on its way, not while it is failed, on its way again during the retry, and not
    //       once it is read
    #[test]
    fn a_body_is_in_flight_until_it_fails_and_again_while_it_is_retried() {
        let mut cache = Cache::default();
        assert!(cache.body_in_flight("b"));
        cache.body_failed("b");
        assert!(!cache.body_in_flight("b"));
        cache.body_retrying("b");
        assert!(cache.body_in_flight("b"));
        cache.body_read("b", "text".into());
        assert!(!cache.body_in_flight("b"));
    }
    use workbench_protocol::{
        namespaces::ConversationEvent,
        wire::{InstanceEpoch, Revision, Sequence},
    };

    fn message(run: &str, index: u64) -> CommittedMessage {
        serde_json::from_value(serde_json::json!({
            "thread": "thr", "run": run, "index": index.to_string(), "role": "assistant",
            "content": {"type": "inline", "payload": {"text": format!("{run}#{index}")}},
        }))
        .unwrap()
    }

    fn page(items: Vec<CommittedMessage>, older: Option<&str>) -> Page<CommittedMessage> {
        Page {
            items,
            next_cursor: older.map(|cursor| PageCursor::new(cursor).unwrap()),
            snapshot_revision: Revision(1),
        }
    }

    fn committed(cache: &mut Cache, sequence: u64, message: CommittedMessage) {
        let event = UiEvent::Conversation(ConversationEvent::MessageCommitted { message });
        deliver(cache, sequence, event);
    }

    fn keys(messages: &[CommittedMessage]) -> Vec<(String, u64)> {
        messages
            .iter()
            .map(|m| (m.run.to_string(), m.index.get()))
            .collect()
    }

    // Given: a run's cache notice
    // When: another notice replaces it, then a clearing event arrives
    // Then: the cache holds the latest one per run, and none after the clear
    #[test]
    fn a_cache_notice_is_the_latest_per_run_and_cleared_by_its_own_event() {
        use workbench_protocol::namespaces::execution::{
            CacheMissComponentView, CacheMissNoticeView, CacheMissReasonView,
        };
        let mut cache = Cache::default();
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        let notice = |request: &str| CacheMissNoticeView {
            request_id: request.into(),
            reason: CacheMissReasonView::UnexplainedInputChange,
            components: vec![CacheMissComponentView::System],
        };
        let change = |notice| {
            UiEvent::Execution(ExecutionEvent::CacheMissChanged {
                thread: ThreadId::new("thr").unwrap(),
                run: RunId::new("run-a").unwrap(),
                notice,
            })
        };
        deliver(&mut cache, 1, change(Some(notice("first"))));
        deliver(&mut cache, 2, change(Some(notice("second"))));
        assert_eq!(cache.cache_notices["run-a"].request_id, "second");
        assert_eq!(cache.cache_notices.len(), 1);
        deliver(&mut cache, 3, change(None));
        assert!(cache.cache_notices.is_empty());
        deliver(&mut cache, 4, change(Some(notice("third"))));
        assert_eq!(cache.cache_notices.len(), 1);
    }

    // Given: a thread's history, and no tab that wants run-b
    // When: a page of run-b arrives, then run-b is wanted and its pages arrive
    // Then: only a wanted run keeps a page, an older page goes in front with its
    //       own cursor, and the thread's history is left alone
    #[test]
    fn a_run_page_goes_only_to_a_wanted_run_and_keeps_its_own_cursor() {
        let mut cache = Cache::default();
        cache.history_page("thr", page(vec![message("run-a", 0)], None), false);
        cache.run_history_page("run-b", page(vec![message("run-b", 5)], None), false);
        assert!(!cache.run_history.contains_key("run-b"));

        assert!(cache.want_run("run-b"));
        assert!(!cache.want_run("run-b"), "an open run is not read again");
        let newest = page(vec![message("run-b", 5)], Some("c1"));
        cache.run_history_page("run-b", newest, false);
        assert_eq!(cache.run_older["run-b"].as_ref().unwrap().as_str(), "c1");
        let older = page(vec![message("run-b", 4)], None);
        cache.run_history_page("run-b", older, true);
        assert_eq!(
            keys(&cache.run_history["run-b"]),
            [("run-b".into(), 4), ("run-b".into(), 5)]
        );
        assert_eq!(cache.run_older["run-b"], None);
        assert_eq!(keys(&cache.history["thr"]), [("run-a".into(), 0)]);
        assert_eq!(cache.older["thr"], None);
    }

    // Given: a tab wants run-b but not run-c
    // When: a message of each is committed
    // Then: both reach the thread, and only run-b's reaches a run history
    #[test]
    fn a_committed_message_reaches_the_thread_and_an_open_run_history() {
        let mut cache = Cache::default();
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        cache.want_run("run-b");
        committed(&mut cache, 1, message("run-b", 0));
        committed(&mut cache, 2, message("run-c", 0));
        assert_eq!(
            keys(&cache.history["thr"]),
            [("run-b".into(), 0), ("run-c".into(), 0)]
        );
        assert_eq!(keys(&cache.run_history["run-b"]), [("run-b".into(), 0)]);
        assert!(!cache.run_history.contains_key("run-c"));
    }

    #[test]
    fn forget_run_drops_history_and_cursor() {
        let mut cache = Cache::default();
        cache.want_run("run-b");
        cache.run_history_page("run-b", page(vec![message("run-b", 0)], Some("c")), false);
        cache.forget_run("run-b");
        assert!(!cache.run_history.contains_key("run-b"));
        assert!(!cache.run_older.contains_key("run-b"));
        assert!(cache.want_run("run-b"), "a run opened again is read again");
    }

    #[test]
    fn measuring_revisions_follow_the_contents_of_each_kept_projection() {
        let mut cache = Cache::default();
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        cache.want_run("r");
        let row = message("r", 5);
        cache.history_page("thr", page(vec![row.clone()], Some("older")), false);
        let thread = |c: &Cache| c.thread_revisions("thr").and_then(|r| r.get(&row));
        let run = |c: &Cache| c.run_revisions("r").and_then(|r| r.get(&row));
        let first = thread(&cache).unwrap();
        assert_eq!(run(&cache), None);
        cache.run_history_page("r", page(vec![row.clone()], None), false);
        assert_ne!(run(&cache), Some(first));
        let run_first = run(&cache).unwrap();

        cache.history_page("thr", page(vec![message("r", 4)], None), true);
        assert_eq!(thread(&cache), Some(first));
        assert_eq!(run(&cache), Some(run_first));
        let mut changed = row.clone();
        changed.content = MessageContent::Inline { text: "r!5".into() };
        committed(&mut cache, 1, changed);
        assert_ne!(thread(&cache), Some(first));
        assert_ne!(run(&cache), Some(run_first));

        let (_, lease) = cache.run_layout_lease("r").unwrap();
        cache.forget_run("r");
        assert!(lease.upgrade().is_none());
        assert_eq!(run(&cache), None);
        assert!(thread(&cache).is_some());
        cache.history_replaced("thr", Vec::new(), None);
        assert_eq!(thread(&cache), None);

        assert_eq!(cache.body_revision("b"), None);
        cache.body_read("b", "first".into());
        let mut another = cache.clone();
        another.body_read("b", "other".into());
        cache.body_read("b", "third".into());
        assert_ne!(another.body_revision("b"), cache.body_revision("b"));
    }

    // Given: run-b kept by one cache, then forgotten and kept again, and by another cache
    // When: their generations are compared
    // Then: a run has one generation while it is kept, none once forgotten, and no two
    //       histories of it ever share one
    #[test]
    fn a_run_history_has_a_generation_of_its_own() {
        let mut cache = Cache::default();
        assert_eq!(cache.run_generation("run-b"), None);
        assert!(cache.want_run("run-b"));
        let first = cache.run_generation("run-b").unwrap();
        assert!(!cache.want_run("run-b"));
        assert_eq!(cache.run_generation("run-b"), Some(first), "kept: the same");
        assert!(cache.run_is_current("run-b", first));

        cache.forget_run("run-b");
        assert_eq!(cache.run_generation("run-b"), None);
        assert!(!cache.run_is_current("run-b", first));
        assert!(cache.want_run("run-b"));
        let again = cache.run_generation("run-b").unwrap();
        assert_ne!(again, first);
        assert!(!cache.run_is_current("run-b", first));

        let mut replaced = Cache::default();
        assert!(replaced.want_run("run-b"));
        let other = replaced.run_generation("run-b").unwrap();
        assert!(other != first && other != again);
    }

    // Given: a wanted run-b and a run-c no tab wants
    // When: the first page of each fails, then run-b's newest page arrives
    // Then: only run-b is marked failed, and its newest page clears the mark
    #[test]
    fn a_failed_first_page_is_marked_until_a_newest_page_arrives() {
        let mut cache = Cache::default();
        cache.want_run("run-b");
        cache.run_failed("run-b");
        cache.run_failed("run-c");
        assert!(cache.run_read_failed("run-b"));
        assert!(!cache.run_read_failed("run-c"), "no tab wants run-c");
        assert!(
            !cache.want_run("run-b"),
            "a failed run is not asked for every frame"
        );
        cache.run_history_page("run-b", page(vec![message("run-b", 0)], None), false);
        assert!(!cache.run_read_failed("run-b"));
    }

    // Given: the newest page of a thread holds only a subagent's messages
    // When: the thread view asks whether to read further back
    // Then: the next older page is asked for once per cursor, and no more once a
    //       root's message is kept or the history begins
    #[test]
    fn a_page_of_subagent_messages_reads_older_pages_until_a_root_message() {
        let mut cache = Cache::default();
        let child: RunSummary = serde_json::from_value(serde_json::json!({
            "id": "run-c", "thread": "thr", "role": "worker", "phase": "running",
            "revision": "1", "parent_run": "run-r",
        }))
        .unwrap();
        cache.runs.insert("run-c".into(), child);
        assert!(!cache.read_older_for_roots("thr"), "nothing kept yet");
        cache.history_page("thr", page(vec![message("run-c", 9)], Some("c1")), false);
        assert!(cache.read_older_for_roots("thr"));
        assert!(!cache.read_older_for_roots("thr"), "asked once per cursor");
        cache.history_page("thr", page(vec![message("run-c", 8)], Some("c2")), true);
        assert!(cache.read_older_for_roots("thr"));
        cache.history_page("thr", page(vec![message("run-r", 0)], Some("c3")), true);
        assert!(!cache.read_older_for_roots("thr"), "a root's message shows");

        // A refreshed newest page may name a cursor asked for before.
        cache.history_page("thr", page(vec![message("run-c", 9)], Some("c1")), false);
        assert!(cache.read_older_for_roots("thr"));
        cache.history_page("thr", page(vec![message("run-c", 9)], None), false);
        assert!(!cache.read_older_for_roots("thr"), "the history begins");
    }

    // Given: a run whose older read was asked for, then forgotten with its tab
    // When: the read fails late, the tab opens again, and a failure of the new tab is
    //       followed by its first page
    // Then: the late failure leaves nothing to retry, and the first page clears a failure
    #[test]
    fn an_older_read_failure_does_not_outlive_its_run_tab() {
        let mut cache = Cache::default();
        assert!(cache.want_run("run-b"));
        cache.older_asked("run-b");
        cache.forget_run("run-b");
        cache.older_failed("run-b");
        assert!(!cache.older_read_failed("run-b"));

        assert!(cache.want_run("run-b"));
        cache.older_failed("run-b");
        assert!(cache.older_read_failed("run-b"));
        cache.run_history_page("run-b", page(vec![message("run-b", 1)], Some("c1")), false);
        assert!(!cache.older_read_failed("run-b"));
    }

    fn deliver(cache: &mut Cache, sequence: u64, event: UiEvent) {
        let delivered = cache.event(EventEnvelope {
            subscription_id: workbench_protocol::ids::SubscriptionId::new("sub").unwrap(),
            caused_by_request_id: None,
            cursor: EventCursor {
                core_epoch: InstanceEpoch(1),
                sequence: Sequence(sequence),
            },
            event,
        });
        assert!(delivered);
    }

    #[test]
    fn only_a_delivered_context_delta_of_a_known_run_is_context_only() {
        use workbench_protocol::ids::SubscriptionId;

        let mut cache = Cache::default();
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        let run = RunSummary {
            id: RunId::new("run-1").unwrap(),
            thread: ThreadId::new("thread").unwrap(),
            parent_run: None,
            role: RunRole::Worker,
            phase: RunPhase::Running,
            waiting_kind: None,
            idle_compact_due_at: None,
            automatic_wake_failure: None,
            context: None,
            revision: Revision(1),
        };
        let envelope = |sequence, epoch, run| EventEnvelope {
            subscription_id: SubscriptionId::new("sub").unwrap(),
            caused_by_request_id: None,
            cursor: EventCursor {
                core_epoch: InstanceEpoch(epoch),
                sequence: Sequence(sequence),
            },
            event: UiEvent::Execution(ExecutionEvent::RunChanged { run }),
        };
        let mut deliver = |e, expected| {
            let mut classification = None;
            let valid =
                cache.event_delivering(e, |_, context_only| classification = Some(context_only));
            assert_eq!(classification, expected);
            valid
        };
        assert!(deliver(envelope(1, 1, run.clone()), Some(false)));
        let updated = RunSummary {
            context: Some(RunContextUsage {
                used_tokens: 3_000,
                window_tokens: 12_000,
            }),
            revision: Revision(2),
            ..run
        };
        assert!(deliver(envelope(2, 1, updated.clone()), Some(true)));
        assert!(deliver(envelope(2, 1, updated.clone()), None));
        assert!(!deliver(envelope(3, 2, updated.clone()), None));
        let terminal = RunSummary {
            phase: RunPhase::Done,
            waiting_kind: None,
            idle_compact_due_at: None,
            automatic_wake_failure: None,
            context: None,
            ..updated
        };
        assert!(deliver(envelope(3, 1, terminal.clone()), Some(false)));
        assert_eq!(cache.runs.get("run-1"), Some(&terminal));
    }

    fn started(call: &str) -> UiEvent {
        UiEvent::Execution(ExecutionEvent::ToolStarted {
            tool: serde_json::from_value(serde_json::json!({
                "thread": "thr", "run": "run-a", "call_id": call, "tool_name": "shell",
                "elapsed_ms": 0,
            }))
            .unwrap(),
        })
    }

    fn finished(call: &str) -> UiEvent {
        UiEvent::Execution(ExecutionEvent::ToolFinished {
            thread: workbench_protocol::ids::ThreadId::new("thr").unwrap(),
            run: workbench_protocol::ids::RunId::new("run-a").unwrap(),
            call_id: call.into(),
            status: workbench_protocol::namespaces::execution::ToolActivityStatus::Succeeded,
            duration_ms: Some(1_500),
        })
    }

    fn call_row(call: &str) -> CommittedMessage {
        serde_json::from_value(serde_json::json!({
            "thread": "thr", "run": "run-a", "index": "7", "role": "tool",
            "content": {"type": "inline", "payload": {"text": "done"}},
            "tool": {"tool_name": "shell", "call_id": call, "status": "succeeded"},
        }))
        .unwrap()
    }

    fn live_calls(cache: &Cache) -> Vec<(String, bool)> {
        cache
            .live_tools
            .shown(|_| true)
            .iter()
            .map(|live| (live.tool.call_id.clone(), live.running()))
            .collect()
    }

    // Given: a call started, then finished
    // When: its committed row arrives by event, and by a page of history for another call
    // Then: it stays (finished) until its row is known, and then it is gone
    #[test]
    fn a_live_call_stays_until_its_committed_row_is_known() {
        let mut cache = Cache::default();
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        deliver(&mut cache, 1, started("one"));
        deliver(&mut cache, 2, started("two"));
        assert_eq!(
            live_calls(&cache),
            [("one".into(), true), ("two".into(), true)]
        );
        deliver(&mut cache, 3, finished("one"));
        assert_eq!(
            live_calls(&cache),
            [("one".into(), false), ("two".into(), true)]
        );
        committed(&mut cache, 4, call_row("one"));
        assert_eq!(live_calls(&cache), [("two".into(), true)]);
        cache.history_page("thr", page(vec![call_row("two")], None), false);
        assert!(cache.live_tools.is_empty());
    }

    // Given: a call whose committed row is known, by event or by a page
    // When: its start arrives afterwards
    // Then: no live call is kept: the card must not come back
    #[test]
    fn a_start_after_its_committed_row_keeps_nothing() {
        let mut cache = Cache::default();
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        committed(&mut cache, 1, call_row("one"));
        deliver(&mut cache, 2, started("one"));
        assert!(cache.live_tools.is_empty());

        let mut cache = Cache::default();
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        cache.history_page("thr", page(vec![call_row("two")], None), false);
        deliver(&mut cache, 1, started("two"));
        deliver(&mut cache, 2, finished("two"));
        assert!(cache.live_tools.is_empty());
    }

    // Given: a thread and a run each kept with a newest page and one older page
    // When: they are read again as a chain that ends in the page holding the oldest kept row,
    //       while a row arrives by event after the last one read
    // Then: the chain replaces the rows and the older cursor, and the event's row stays
    #[test]
    fn a_reminder_refresh_replaces_the_rows_and_the_cursor_together() {
        let rows = |range: std::ops::RangeInclusive<u64>| {
            range.map(|index| message("r", index)).collect::<Vec<_>>()
        };
        let mut cache = Cache::default();
        assert!(cache.want_run("r"));
        cache.history_page("thr", page(rows(5..=9), Some("older-1")), false);
        cache.history_page("thr", page(rows(1..=4), Some("old-token")), true);
        cache.run_history_page("r", page(rows(5..=9), Some("older-1")), false);
        cache.run_history_page("r", page(rows(1..=4), Some("old-token")), true);
        cache.history.get_mut("thr").unwrap().push(message("r", 10));
        cache
            .run_history
            .get_mut("r")
            .unwrap()
            .push(message("r", 10));

        cache.history_replaced(
            "thr",
            rows(0..=9),
            Some(PageCursor::new("new-token").unwrap()),
        );
        cache.run_history_replaced(
            "r",
            rows(0..=9),
            Some(PageCursor::new("new-token").unwrap()),
        );

        let all = keys(&rows(0..=10));
        assert_eq!(keys(&cache.history["thr"]), all);
        assert_eq!(keys(&cache.run_history["r"]), all);
        assert_eq!(cache.older["thr"].as_ref().unwrap().as_str(), "new-token");
        assert_eq!(cache.run_older["r"].as_ref().unwrap().as_str(), "new-token");
    }
}
