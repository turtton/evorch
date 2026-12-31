//! The single desktop actor. Closing the UI drops the connection; it never
//! schedules a stop. Only explicit human actions can issue state-changing wire
//! commands, and a command with a lost reply is reconciled, never replayed.
mod catch_up;
#[cfg(test)]
mod catch_up_measure;
#[cfg(all(test, target_os = "linux"))]
mod catch_up_serve_tests;
#[cfg(test)]
mod catch_up_tests;
#[cfg(test)]
pub(super) mod click_support;
#[cfg(test)]
mod continue_refusal_tests;
#[cfg(not(target_arch = "wasm32"))]
mod data;
#[cfg(test)]
mod desktop_bubble_tests;
#[cfg(test)]
mod detail_dispatch_tests;
mod history;
// The Browser pane's HTML read is of the desktop (ADR 0045 K5).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(in crate::core_client) mod html_artifact;
#[cfg(test)]
mod legacy_questions_tests;
mod queue;
#[cfg(test)]
mod resync_tests;
mod shell_output;
#[cfg(all(test, target_os = "linux"))]
mod starting_tests;
/// The connection of a browser tab (`wasm32`), which the desktop tests run too.
#[cfg(any(target_arch = "wasm32", test))]
pub mod web;
use super::auto_reconnect;
#[cfg(not(target_arch = "wasm32"))]
use super::auto_reconnect::{AutoReconnect, LiveCoreBackoff};
#[cfg(not(target_arch = "wasm32"))]
use super::disconnect_log::{Episode, SessionEnd};
use super::features::data::DataAction;
#[cfg(not(target_arch = "wasm32"))]
use super::launch_progress::{self, LaunchProgress};
use super::link::{CoreLink, CoreSubscription};
use super::reread::{self, Cause, Read};
#[cfg(not(target_arch = "wasm32"))]
use data::DataReaders;

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;
#[cfg(not(target_arch = "wasm32"))]
use workbench_client::WorkbenchClient;
use workbench_client::{ClientError, Subscription, TransportError};
use workbench_protocol::namespaces::{
    ApprovalsQuery, ApprovalsReply, ExecutionCommand, ExecutionQuery,
};
use workbench_protocol::namespaces::{
    ProjectionEvent, ProjectionQuery, ProjectionReply, browser::BrowserCommand,
};
use workbench_protocol::{
    commands::{Command, CommandDisposition, CommandReply},
    conversation::{ConversationCommand, ConversationResult},
    errors::ErrorCode,
    events::{EventEnvelope, Subscribe, SubscriptionScope, UiEvent},
    ids::{BodyId, ProjectId, RequestId, RunId, ThreadId},
    queries::{CommandReceiptState, PageRequest, Query, QueryReply, ReadBody, ReadSnapshot},
    wire::ByteOffset,
};

use super::{
    Shared,
    attachments::ExpectedUploadReply,
    cache::{Cache, RunGeneration},
    click_ops::Click,
    features::{FeatureAction, FeatureError, FeatureId, FeatureReply, FeatureRequest, HeldReply},
};

pub enum Action {
    CleanStop {
        projection: u64,
        observation: Option<workbench_protocol::namespaces::lifecycle::restart::StopObservation>,
    },
    Command {
        command: Command,
        draft: Option<(String, u64)>,
    },
    /// The newest (or, with `true`, the next older) page of a thread's committed
    /// history, or of one run of it in one generation of its kept history.
    History(ThreadId, Option<(RunId, RunGeneration)>, bool),
    Body(BodyId),
    ApprovalInput(workbench_protocol::views::ApprovalView),
    /// The lane reports around a question group the person is shown (read-only).
    /// Read what a question group refers to and the reports around it. `request` numbers the
    /// read and `projection` is the one it was asked in: an answer for another is dropped.
    QuestionContext {
        thread: ThreadId,
        group: workbench_protocol::ids::QuestionGroupId,
        request: u64,
        projection: u64,
    },
    /// Read the questions of a replaced group, answered and cancelled ones included.
    OldQuestions {
        thread: ThreadId,
        group: workbench_protocol::ids::QuestionGroupId,
        projection: u64,
    },
    /// The one read of the run of an accepted press that no event settled.
    ReadClickTarget(super::click_ops::Reread),
    Upload {
        project: ProjectId,
        thread: ThreadId,
        file: crate::attachments::AttachmentFile,
    },
    /// A request of a feature (`features/`): typed, tagged, answered through
    /// `Shared::features`. The feature gets no connection of its own.
    Feature(FeatureAction),
    /// The one verified HTML read of the Browser pane (start or cancel), on this connection.
    Html(html_artifact::HtmlAction),
    Data(DataAction),
    /// Read a thread's input receipts again (the retry of a read that failed).
    Receipts(ThreadId),
    /// The retained output of a shell job a card shows, read once per projection. The
    /// answer belongs to `projection` and is dropped when another one is installed.
    ShellOutput {
        projection: u64,
        request: workbench_protocol::namespaces::execution::shell::ReadShellOutput,
    },
    /// The Update tab (see `update`): what needs this connection.
    #[cfg(not(target_arch = "wasm32"))]
    Update(super::update::UpdateAction),
    /// What the person asked of a message a browser tab sent (see `web_shell::outbox`).
    Web(WebAction),
    Reconnect,
    Shutdown,
}

impl Action {
    /// The card snapshot read this action asks for, with its page: a test outside the crate holds
    /// one before it reaches the connection and asks whether it is still waited for.
    pub fn snapshot_read(
        &self,
    ) -> Option<(
        html_artifact::HtmlReadScope,
        &workbench_protocol::namespaces::artifacts::ArtifactRef,
    )> {
        match self {
            Self::Html(html_artifact::HtmlAction::Snapshot(scope, artifact)) => {
                Some((*scope, artifact))
            }
            _ => None,
        }
    }
}

/// A bubble of the Web's outbox, pressed.
pub enum WebAction {
    /// Send the request again, as it was first sent, if the core has no record of it.
    Resend(RequestId),
}

pub(super) fn update(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    f: impl FnOnce(&mut Shared),
) {
    publish(shared, ctx, |state| (f(state), Repaint::Now));
}

enum Repaint {
    #[cfg(any(target_arch = "wasm32", test))]
    None,
    Now,
    #[cfg(any(target_arch = "wasm32", test))]
    Single,
    After(std::time::Duration),
}

fn publish<T>(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    f: impl FnOnce(&mut Shared) -> (T, Repaint),
) -> T {
    let (changed, result, repaint) = {
        let mut state = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (result, repaint) = f(&mut state);
        #[cfg(test)]
        {
            let shown = state.cache.cursor();
            state.published.push(shown);
        }
        (state.changed.clone(), result, repaint)
    };
    changed.notify_waiters();
    match repaint {
        #[cfg(any(target_arch = "wasm32", test))]
        Repaint::None => {}
        Repaint::Now => ctx.request_repaint(),
        // A positive delay still runs on the next RAF without egui's extra settling paint.
        #[cfg(any(target_arch = "wasm32", test))]
        Repaint::Single => ctx.request_repaint_after(std::time::Duration::from_nanos(1)),
        Repaint::After(delay) => ctx.request_repaint_after(delay),
    }
    result
}

/// How long the screen may wait to show what only the live view of a run changes: what the
/// model is writing, the output of a shell job, the machine's load. It is a scheduled repaint,
/// not a promise: a heavy frame, a loaded machine or a hidden window show it later, and it is
/// not a cap on how often the screen is drawn (input and every other event draw at once).
/// Whatever arrives within it is drawn once, as the newest state; a state replaced sooner than
/// that may never be drawn, and a state is never drawn out of order. The end of a reply clears
/// what the model was writing the same way, so that clearing can show one wait later.
#[cfg(not(target_arch = "wasm32"))]
pub(super) const LIVE_REPAINT: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether the screen may defer showing this event without holding up other events.
fn redraw_may_wait(event: &UiEvent) -> bool {
    use workbench_protocol::namespaces::{
        ConversationEvent, ExecutionEvent, diagnostics::DiagnosticsEvent,
    };
    matches!(
        event,
        UiEvent::Conversation(ConversationEvent::ComposingChanged {
            preview: Some(_),
            ..
        }) | UiEvent::Execution(ExecutionEvent::ShellJobOutput { .. })
            | UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged { .. })
    )
}

/// Apply what the reader holds (see `catch_up`) and publish it once. The state and whoever
/// waits for it are told at once; only the repaint is scheduled when every event is one the
/// screen may show later and the run did not end the session.
#[cfg(not(target_arch = "wasm32"))]
fn apply_received(
    stands: impl Fn(&Shared) -> bool,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    events: Vec<EventEnvelope>,
    orderly: bool,
) -> catch_up::Applied {
    let may_wait = events.iter().all(|e| redraw_may_wait(&e.event));
    publish(shared, ctx, |s| {
        let applied = catch_up::apply(stands, s, events, orderly, web_time::Instant::now());
        let repaint = if !may_wait || applied.end.is_some() {
            Repaint::Now
        } else {
            Repaint::After(LIVE_REPAINT)
        };
        (applied, repaint)
    })
}

/// What the actor does with events the reader holds, for screen tests outside this module.
#[cfg(test)]
pub(super) fn apply_received_for_test(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    events: Vec<EventEnvelope>,
) {
    let _ = apply_received(|_| true, shared, ctx, events, false);
}

#[derive(Clone)]
enum Pending {
    /// `draft` is cleared when the core accepts; the thread's files go with it
    /// only when `takes_files`.
    Command {
        draft: Option<(String, u64)>,
        takes_files: bool,
        /// The command is a Stop of a conversation: the reason it is refused is kept for the
        /// one-column Web (see `Shared::stop_notice`).
        stop: bool,
        /// The submission of the chat message it carries: what its bubble in a browser tab is bound
        /// to, so a refusal acts on that message and not on another one of the same thread.
        submission: Option<String>,
        /// The command creates a thread other than the draft's (`/run`): the draft's own
        /// screen stays what it was.
        elsewhere: bool,
        /// The thread whose Continue refusal this command settles (its own, or a message to
        /// it): `None` for every other command, and for every command of the Web, which has no
        /// such display.
        continues: Option<String>,
        /// The command is a Continue, whose refusal is shown.
        explicit_continue: bool,
        /// The order the desktop issued it in (see `Shared::settle_continue`); `0` when unused.
        issued: u64,
        /// The pressed button that waits for this command (see `click_ops`).
        click: Option<Click>,
    },
    Upload {
        thread: String,
        id: String,
        expected: ExpectedUploadReply,
    },
    /// The creation of a branch (`BranchThread`) whose destination is `thread`.
    Branch {
        thread: ThreadId,
    },
    Feature {
        feature: FeatureId,
        tag: u64,
    },
}

impl Pending {
    fn rejection_status(&self, state: &Shared, reason: &str) -> String {
        if let Self::Command {
            continues: Some(thread),
            explicit_continue: true,
            ..
        } = self
        {
            let title = state
                .cache
                .threads
                .get(thread.as_str())
                .map_or(thread.as_str(), |summary| summary.title.as_str());
            format!("Continue refused ({title}): {reason}")
        } else if matches!(self, Self::Branch { .. }) {
            crate::model::failure_text::english(reason)
        } else {
            reason.to_owned()
        }
    }

    fn rejected(&self, state: &mut Shared, error: &str) {
        self.rejected_with(state, FeatureError::new(error));
    }

    fn rejected_with(&self, state: &mut Shared, error: FeatureError) {
        if let Self::Command {
            click: Some(click), ..
        } = self
        {
            state.clicks.rejected(click, &error.message);
        }
        if let Self::Command {
            continues: Some(thread),
            explicit_continue: true,
            issued,
            ..
        } = self
        {
            state.settle_continue(thread, *issued, Some(error.message.clone()));
        }
        match self {
            Self::Feature { feature, tag } => {
                state
                    .features
                    .reply(*feature, *tag, FeatureReply::Command(Err(error)));
            }
            Self::Command {
                draft: Some((thread, _)),
                submission,
                ..
            } => {
                state.sending.remove(thread);
                if state.web_outbox.is_active()
                    && state
                        .new_conversations
                        .values()
                        .any(|new| new.as_str() == thread)
                {
                    state.web_first_message_refused(thread, submission.as_deref());
                } else {
                    state.web_outbox.refused(thread, &error.message);
                }
                if let Some(submission) = submission {
                    state.web_outbox.desktop_refused(submission, &error.message);
                }
            }
            Self::Branch { thread } => state.branching.failed(thread, error.message),
            Self::Upload { thread, id, .. } => {
                if let Some(image) = state
                    .attachment_drafts
                    .get_mut(thread)
                    .into_iter()
                    .flatten()
                    .find(|i| i.id == *id)
                {
                    image.uploading = false;
                    image.uncertain = false;
                }
            }
            _ => (),
        }
    }
}

pub(crate) const CONNECTING: &str = "Connecting to the core…";
pub(crate) const NOT_SENT: &str =
    "Not sent: the core is disconnected. Your input is kept while reconnection continues.";
/// Why a desktop bubble says its message was not sent, when the window itself held it back.
pub(crate) const HELD_REREAD: &str = "the session was read again before it went out";
pub(crate) const HELD_DISCONNECTED: &str = "the core is disconnected";
pub(crate) const HELD_FILES_CHANGED: &str = "its files changed before it went out";
pub(crate) const HELD_MESSAGE_CHANGED: &str = "the message changed before it went out";
pub(crate) const HELD_FILES_NOT_READY: &str = "its files are not ready";

const SNAPSHOT_BUFFER_EVENTS: usize = 256;
const SNAPSHOT_BUFFER_BYTES: usize = 2 * 1024 * 1024;
/// The pages after the first. The first is the core's to size (it is the answer to the
/// subscribe, which other clients read too); the rest are most of the round trips of a
/// large projection, and a page of this size is still far below the frame limit.
const SNAPSHOT_PAGE_LIMIT: u32 = workbench_protocol::limits::MAX_PAGE_SIZE;

/// Where unanswered questions of an earlier version are stuck, as the core reports them: every
/// page, read to the end, so no conversation is left out by a bound. A page that cannot be read
/// makes the whole read `Failed` instead of a list that looks complete and is not.
async fn read_legacy_questions(client: &impl CoreLink) -> super::cache::LegacyQuestions {
    use workbench_protocol::namespaces::{LegacyPendingQuery, QuestionsQuery, QuestionsReply};
    collect_legacy_questions(|cursor| async move {
        let query = QuestionsQuery::GetLegacyPendingQuestions(LegacyPendingQuery {
            thread: None,
            page: workbench_protocol::queries::PageRequest {
                cursor,
                limit: SNAPSHOT_PAGE_LIMIT,
            },
        });
        match client.query(Query::Questions(query)).await {
            Ok(QueryReply::Questions(QuestionsReply::LegacyPending(page))) => Ok(page),
            other => Err(failure_reason(&other)),
        }
    })
    .await
}

/// Follows the pages `fetch` returns until the last, keeping every entry. One page that fails
/// fails the read.
async fn collect_legacy_questions<F, Fut>(mut fetch: F) -> super::cache::LegacyQuestions
where
    F: FnMut(Option<workbench_protocol::ids::PageCursor>) -> Fut,
    Fut: std::future::Future<
            Output = Result<
                workbench_protocol::views::Page<
                    workbench_protocol::views::LegacyPendingQuestionsEntry,
                >,
                String,
            >,
        >,
{
    let mut entries = Vec::new();
    let mut cursor = None;
    loop {
        match fetch(cursor.take()).await {
            Ok(page) => {
                entries.extend(page.items);
                match page.next_cursor {
                    Some(next) => cursor = Some(next),
                    None => return super::cache::LegacyQuestions::Loaded(entries),
                }
            }
            Err(reason) => return super::cache::LegacyQuestions::Failed(reason),
        }
    }
}

/// The projection at the snapshot cut.
pub async fn snapshot(
    client: &impl CoreLink,
    subscription: &mut impl CoreSubscription,
) -> Result<Cache, String> {
    snapshot_delivering(client, subscription, &reread::Progress::default())
        .await
        .map(|(cache, ..)| cache)
        .map_err(|fault| fault.to_string())
}

/// Why a snapshot was not read.
enum SnapshotFault {
    /// It did not settle, and nothing says another read would.
    Failed(String),
    /// The core ended the subscription while it was paged: what had arrived so
    /// far, the ending last. It is the core's own word (its goodbye, the evidence
    /// of a restart) and must reach the caller, not be dropped as a snapshot error.
    Ended(Vec<EventEnvelope>, Read),
    /// The cut cannot be completed, and a new one on this connection can: the
    /// buffer for the events that arrive meanwhile overflowed, or a page query
    /// answered with the structured `ResyncRequired`.
    Resync(Cause, Read),
}

impl std::fmt::Display for SnapshotFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => f.write_str(error),
            Self::Ended(..) => f.write_str("snapshot stream requires resync"),
            Self::Resync(..) => f.write_str("snapshot read requires resync"),
        }
    }
}

impl From<String> for SnapshotFault {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<&str> for SnapshotFault {
    fn from(error: &str) -> Self {
        Self::Failed(error.into())
    }
}

/// [`snapshot`], and the events that arrived while it was being read and apply
/// after it (the features rebuild from them), with what the read took.
async fn snapshot_delivering(
    client: &impl CoreLink,
    subscription: &mut impl CoreSubscription,
    progress: &reread::Progress,
) -> Result<(Cache, Vec<UiEvent>, Read), SnapshotFault> {
    let started = subscription.started().clone();
    let mut cache = Cache::default();
    let Some(id) = started.snapshot_id else {
        return Err("snapshot was required but the core returned replay".into());
    };
    let mut page = started.initial_page.ok_or("snapshot has no initial page")?;
    let mut read = Read {
        pages: 1,
        ..Read::default()
    };
    progress.set(read);
    let mut buffered = Vec::<EventEnvelope>::new();
    let mut bytes = 0;
    let mut visited = BTreeSet::new();
    loop {
        for item in page.items {
            cache.snapshot(item);
        }
        let Some(cursor) = page.next_cursor else {
            break;
        };
        if !visited.insert(cursor.to_string()) {
            return Err("snapshot cursor repeated".into());
        }
        let next = client.query(Query::Projection(ProjectionQuery::ReadSnapshot(
            ReadSnapshot {
                snapshot_id: id.clone(),
                page: PageRequest {
                    cursor: Some(cursor),
                    limit: SNAPSHOT_PAGE_LIMIT,
                },
            },
        )));
        tokio::pin!(next);
        let reply = loop {
            tokio::select! {
                // The events that came before the page are taken before it, in the order
                // they arrived: what fits the buffer does not depend on which branch the
                // runtime tries first.
                biased;
                event = subscription.next() => {
                    let event = event.ok_or("subscription ended while paging snapshot")?;
                    if event.event.ends_subscription() {
                        buffered.push(event);
                        return Err(SnapshotFault::Ended(buffered, read));
                    }
                    bytes += serde_json::to_vec(&event).map_err(|e| e.to_string())?.len();
                    read.events = buffered.len() + 1;
                    read.bytes = bytes;
                    progress.set(read);
                    if buffered.len() >= SNAPSHOT_BUFFER_EVENTS {
                        return Err(SnapshotFault::Resync(Cause::BufferEvents, read));
                    }
                    if bytes > SNAPSHOT_BUFFER_BYTES {
                        return Err(SnapshotFault::Resync(Cause::BufferBytes, read));
                    }
                    buffered.push(event);
                }
                reply = &mut next => match reply {
                    Ok(reply) => break reply,
                    Err(error) => {
                        // The query fails when the connection closes, and the core's
                        // goodbye was queued before that: read it before reporting
                        // the failure, as the select may have chosen this branch. The
                        // same goes for the end of the subscription that came with a
                        // page the core refused as stale.
                        while let Ok(Some(event)) =
                            crate::rt::timeout(std::time::Duration::ZERO, subscription.next()).await
                        {
                            let ends = event.event.ends_subscription();
                            buffered.push(event);
                            if ends {
                                return Err(SnapshotFault::Ended(buffered, read));
                            }
                        }
                        return Err(match error {
                            ClientError::Server(refused)
                                if refused.code == ErrorCode::ResyncRequired =>
                            {
                                SnapshotFault::Resync(Cause::ReadSnapshot, read)
                            }
                            error => SnapshotFault::Failed(error.to_string()),
                        });
                    }
                },
            }
        };
        match reply {
            QueryReply::Projection(ProjectionReply::Snapshot(snapshot))
                if snapshot.snapshot_id == id && snapshot.high_water == started.high_water =>
            {
                read.pages += 1;
                progress.set(read);
                page = snapshot.page
            }
            _ => return Err("snapshot cut changed while paging".into()),
        }
    }
    read.events = buffered.len();
    read.bytes = bytes;
    progress.set(read);
    cache.at(started.high_water);
    let delivered = apply_snapshot_events(&mut cache, buffered)
        .ok_or("snapshot epoch changed; resync required")?;
    Ok((cache, delivered, read))
}

pub(super) fn apply_snapshot_events(
    cache: &mut Cache,
    buffered: impl IntoIterator<Item = EventEnvelope>,
) -> Option<Vec<UiEvent>> {
    let mut delivered = Vec::new();
    for event in buffered {
        // begin_session resets the features before replay. Its structural reads
        // are already stale, so the buffered path needs no invalidation hint.
        if !cache.event_delivering(event, |event, _| delivered.push(event.clone())) {
            return None;
        }
    }
    Some(delivered)
}

/// Clears the time of a re-read when the actor ends.
struct SyncClock(Arc<Mutex<Shared>>);

impl Drop for SyncClock {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resync_started_at = None;
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn serve(
    launcher: core_launcher::Launcher,
    mut actions: mpsc::Receiver<Action>,
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
) {
    // However the actor ends, no time of a re-read is left behind it.
    let launcher = std::sync::Arc::new(launcher);
    let _clock = SyncClock(shared.clone());
    let mut uncertain = Vec::<(RequestId, Pending)>::new();
    let mut auto = AutoReconnect::default();
    let mut live_backoff = LiveCoreBackoff::default();
    let mut episode = Episode::default();
    // A start is authorized only initially, by the allowance after an abnormal
    // loss, or by a manual reconnect. Failed recovery stays connect-only.
    let mut start = true;
    // A core that still answered after the connection to it was lost, connected
    // and waiting for its reconnect pace to elapse.
    let mut live: Option<core_launcher::ConnectedCore> = None;
    // Resolved outcomes for features, held until the next snapshot has replaced
    // the projection and reset the features (see `features`).
    let mut held = Vec::<HeldReply>::new();
    // The successor of a planned restart, already connected and with its session
    // read, found by a connect-only wait (see `wait_for_successor`).
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut successor: Option<(core_launcher::ConnectedCore, Opened)> = None;
    // The update this window started, kept across the session loop: it outlives a connection.
    let mut update_flow: Option<super::update::actor::FlowHandle> = None;
    let mut update_session = super::update::actor::Session::default();
    loop {
        let mut prebuilt = None;
        // A window started by an update only connects, until it has reported.
        let handoff_pending = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update
            .handoff
            .is_some();
        let may_start = std::mem::take(&mut start) && !handoff_pending;
        let connected = match successor.take() {
            Some((core, opened)) => {
                prebuilt = Some(opened);
                Ok(Some(core))
            }
            None => {
                update(&shared, &ctx, |s| {
                    s.disconnect();
                    if may_start {
                        s.status = CONNECTING.into();
                        s.launch.connecting();
                    }
                });
                match live.take() {
                    Some(core) => Ok(Some(core)),
                    None => {
                        let before = WaitingNote::take(&shared);
                        match await_probe(
                            async {
                                let observe = logged_observer(shared.clone(), ctx.clone());
                                if may_start {
                                    launcher
                                        .connect_or_start_with_endpoint_observed(observe)
                                        .await
                                        .map(Some)
                                } else {
                                    launcher
                                        .connect_existing_observed(LIVE_CORE_PROBE, observe)
                                        .await
                                }
                            },
                            &mut actions,
                            &shared,
                            &ctx,
                        )
                        .await
                        {
                            Probed::Done(result) => {
                                // A starting core that went away leaves no progress.
                                if matches!(result, Ok(None)) {
                                    before.restore(&shared, &ctx);
                                }
                                result
                            }
                            Probed::Reconnect => {
                                before.restore(&shared, &ctx);
                                start = true;
                                auto.allow_start();
                                continue;
                            }
                            Probed::Stop => return,
                        }
                    }
                }
            }
        };
        let connected_at = web_time::Instant::now();
        let (client, endpoint, peer_pid) = match connected {
            Ok(Some(connected)) => (connected.client, connected.endpoint, connected.peer_pid),
            result => {
                auto.connect_only();
                if let Err(e) = result {
                    if e.is_incompatible() {
                        update(&shared, &ctx, |s| {
                            if let Some(handoff) = &mut s.update.handoff {
                                handoff.incompatible();
                            }
                        });
                    }
                    tracing::warn!(
                        stage = if may_start { "connect-or-start" } else { "connect-only" },
                        error = %e,
                        since_loss_ms = ?episode.since_loss_ms(connected_at),
                        "could not connect to or start the core"
                    );
                    update(&shared, &ctx, |s| {
                        s.status = auto_reconnect::launch_failure(&e);
                        s.status_detail = Some(e.to_string());
                        s.launch.failed();
                    });
                }
                let delay = live_backoff.next_delay(std::time::Duration::ZERO);
                match pause_for_reconnect(delay, &mut actions, &shared, &ctx).await {
                    Paused::Elapsed => (),
                    Paused::Reconnect => {
                        start = true;
                        auto.allow_start();
                    }
                    Paused::Stop => return,
                }
                continue;
            }
        };
        reconcile_uncertain(&client, &shared, &ctx, &mut uncertain, &mut held).await;
        let mut data = DataReaders::default();
        // One transfer at a time, dropped with the connection it was started on.
        let mut html = html_artifact::HtmlArtifactReader::default();
        let mut session_at = None;
        let mut resync = true;
        let mut reconnect_requested = false;
        let mut orderly = false;
        let mut stop = super::clean_stop::Requests::default();
        update(&shared, &ctx, |s| s.clean_stop.reset());
        update_session.serial = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update
            .new_connection();
        // The core's own notice that ended the subscription, for the log and
        // for the loss it is when it is not a goodbye.
        let mut ended_by: Option<String> = None;
        // Reads of the session given up for another on this connection (see `resync`),
        // and the pause before the next one.
        let mut resyncs = reread::Episode::default();
        let mut resync_pace = std::time::Duration::ZERO;
        // The epoch in the cursor of that notice, to match `previous_epoch` of the core log
        // line that says why the epoch changed.
        let mut ended_epoch: Option<u64> = None;
        'session: while resync {
            data.stop(&shared, &ctx).await;
            resync = false;
            let pace = std::mem::take(&mut resync_pace);
            if !pace.is_zero() {
                tracing::debug!(
                    stage = "resync",
                    event = "pause",
                    delay_ms = u64::try_from(pace.as_millis()).unwrap_or(u64::MAX),
                    "waiting before the session is read again"
                );
                match pause_for_reconnect(pace, &mut actions, &shared, &ctx).await {
                    Paused::Elapsed => (),
                    Paused::Reconnect => {
                        reconnect_requested = true;
                        break 'session;
                    }
                    Paused::Stop => {
                        data.stop(&shared, &ctx).await;
                        discard_unused(&client, &shared).await;
                        release_own(&client, &shared).await;
                        return;
                    }
                }
            }
            let progress = reread::Progress::default();
            let opened = match prebuilt.take() {
                Some(opened) => Ok(opened),
                None => {
                    launch_progress::note(&shared, &ctx, LaunchProgress::reading_state);
                    // While a cut that is being replaced is still on screen, what is done
                    // on it is refused (and the input kept) for the whole read, pages
                    // included; Reconnect and Shutdown are still heard.
                    match open_refusing(
                        &client,
                        &progress,
                        resyncs.active(),
                        &mut actions,
                        &shared,
                        &ctx,
                    )
                    .await
                    {
                        Opening::Done(opened) => *opened,
                        Opening::Reconnect => {
                            resyncs.left(&progress);
                            reconnect_requested = true;
                            break 'session;
                        }
                        Opening::Stop => {
                            resyncs.left(&progress);
                            data.stop(&shared, &ctx).await;
                            discard_unused(&client, &shared).await;
                            release_own(&client, &shared).await;
                            return;
                        }
                    }
                }
            };
            // A cut that could not be completed, or a subscription the core ended with
            // `ResyncRequired`, on a connection that stands: the way on is to read the
            // session again here. What is on screen stays as it was until the new cut is
            // complete; nothing disconnects, probes, starts or spends the crash budget.
            if let Err(failure) = &opened
                && let Some(cause) = resyncable(failure, &client, &shared)
            {
                if let OpenFailed::Ended(events) = failure
                    && let Some(last) = events.last()
                {
                    let ending = format!("{:?}", last.event);
                    let epoch = last.cursor.core_epoch.get();
                    tracing::info!(stage = "snapshot", ended_by = %ending, ended_epoch = epoch, "the core ended the subscription; reading the session again");
                    ended_by = Some(ending);
                    ended_epoch = Some(epoch);
                }
                resync_pace = resyncs.ended(
                    web_time::Instant::now(),
                    reread::During::Snapshot,
                    cause,
                    &progress,
                );
                update(&shared, &ctx, |s| {
                    // The cut a person still sees is not announced: the window says it after
                    // a moment (the band). A first read has no such cut and says so.
                    if !s.syncing() {
                        s.status = reread::RESYNCING.into();
                    }
                });
                resync = true;
                continue 'session;
            }
            let mut stream = match opened {
                Ok(Opened {
                    stream,
                    capabilities,
                    mut cache,
                    delivered,
                    ..
                }) => {
                    // Once per projection, read with the projection and before it is shown: a client
                    // that connects after the update learns where unanswered questions of an earlier
                    // version are stuck. A request made after the session is open could meet the
                    // core's goodbye on the wire and close the connection under it.
                    cache.legacy_questions = Some(read_legacy_questions(&client).await);
                    let late = install(
                        &shared,
                        &ctx,
                        &mut actions,
                        resyncs.active(),
                        std::mem::take(&mut held),
                        (cache, capabilities, delivered),
                    );
                    resyncs.installed(web_time::Instant::now(), &progress);
                    match late {
                        Some(Action::Shutdown) => {
                            data.stop(&shared, &ctx).await;
                            discard_unused(&client, &shared).await;
                            release_own(&client, &shared).await;
                            update_session.ended(&shared, &ctx, launcher.config().config_dir());
                            return;
                        }
                        Some(_) => {
                            reconnect_requested = true;
                            break 'session;
                        }
                        None => {}
                    }
                    let held_queries = std::mem::take(
                        &mut shared
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .held_queries,
                    );
                    for action in held_queries {
                        send_feature(&client, &shared, &ctx, &mut uncertain, action).await;
                    }
                    session_at = Some(web_time::Instant::now());
                    update(&shared, &ctx, |s| {
                        if let Some(handoff) = &mut s.update.handoff {
                            handoff.session_usable(peer_pid);
                        }
                    });
                    auto.allow_start();
                    episode.recovered(web_time::Instant::now());
                    ended_by = None;
                    ended_epoch = None;
                    stream
                }
                Err(
                    failure @ (OpenFailed::Subscribe(_)
                    | OpenFailed::Snapshot(_)
                    | OpenFailed::Resync(..)),
                ) => {
                    if matches!(failure, OpenFailed::Resync(..))
                        && planned_restart_seen(&client, &shared)
                    {
                        // A cut that could not be completed while the core has announced
                        // its restart: the restart wait below takes the session over
                        // before `disconnect` forgets the evidence, and this connection
                        // is not asked for another subscription.
                        resyncs.failed(&progress);
                        break;
                    }
                    let (stage, error) = match failure {
                        OpenFailed::Subscribe(error) => ("subscribe", error),
                        OpenFailed::Snapshot(error) => ("snapshot", error),
                        // Only a connection that closed meanwhile gets here (`resyncable`).
                        OpenFailed::Resync(..) => (
                            "snapshot",
                            "the connection closed while the snapshot was read".to_owned(),
                        ),
                        OpenFailed::Ended(..) => unreachable!(),
                    };
                    tracing::warn!(stage, %error, "could not rebuild the core session");
                    resyncs.failed(&progress);
                    auto.connect_only();
                    update(&shared, &ctx, |s| {
                        s.disconnect();
                        s.status = "Could not read core state. Retrying…".into();
                        s.status_detail = Some(error);
                        s.launch.failed();
                    });
                    let session = session_at
                        .take()
                        .map_or(std::time::Duration::ZERO, |at| at.elapsed());
                    let delay = live_backoff.next_delay(session);
                    match pause_for_reconnect(delay, &mut actions, &shared, &ctx).await {
                        Paused::Elapsed => {
                            resync = matches!(
                                client.connection_state(),
                                workbench_client::ConnectionState::Connected
                            );
                        }
                        Paused::Reconnect => {
                            reconnect_requested = true;
                            break;
                        }
                        Paused::Stop => return,
                    }
                    continue;
                }
                Err(OpenFailed::Ended(events)) => {
                    resyncs.failed(&progress);
                    // The core spoke while the snapshot was paged: its goodbye
                    // and the evidence of a restart count as if they had come
                    // through the session loop, and the session is over. Any
                    // other ending that is not read again in place (see
                    // `resyncable`: a resync notice while a restart is planned or
                    // the connection is gone, any other close) is not the
                    // person's doing: it is a loss, reconnected below.
                    for event in &events {
                        if event.event.ends_subscription() {
                            ended_by = Some(format!("{:?}", event.event));
                            ended_epoch = Some(event.cursor.core_epoch.get());
                        }
                    }
                    update(&shared, &ctx, |s| {
                        orderly |= catch_up::apply_events(s, events);
                    });
                    break;
                }
            };
            loop {
                if html.held().is_some() {
                    let shared = shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    reclaim_html(&shared, &mut html);
                }
                let upload = if stream.end().is_none() {
                    next_upload(&shared, &uncertain)
                } else {
                    None
                };
                tokio::select! {
                    _ = client.closed() => break,
                    change = stop.changed() => {
                        use super::clean_stop::Change;
                        match change {
                            Change::Fact(followup, update_data) =>
                                update(&shared, &ctx, |s| s.clean_stop.observe(update_data, followup)),
                            Change::Refused(followup, reason) =>
                                update(&shared, &ctx, |s| s.clean_stop.refuse(reason, followup)),
                            Change::None => {}
                        }
                    }
                    completion = html.next() => update(&shared, &ctx, |s| deliver_html(s, completion)),
                    () = std::future::ready(()), if upload.is_some() => {
                        // The reader can end the stream after this upload was selected.
                        if stream.end().is_none() {
                            let (command, pending) = upload.expect("upload branch enabled");
                            send_command(&client, &shared, &ctx, &mut uncertain, command, pending).await;
                        }
                    }
                    event = stream.next_ready() => {
                        let Some(events) = event else { break };
                        // Everything the reader already holds is applied under one hold of
                        // the lock and published once, so a frame never draws the cut between
                        // two of these events.
                        let applied = apply_received(|s| stands_in(&client, s), &shared, &ctx, events, orderly);
                        orderly = applied.orderly;
                        match applied.end {
                            Some(catch_up::End::Resync { ending, epoch, reason }) => {
                                // Not delivered: the cut on screen (its live tools and what the
                                // model was writing included) stays as it was until the new one
                                // is complete, and the session is read again on this connection.
                                // The key that matches the core's `previous_epoch` line, as for
                                // an ending that is not read again in place.
                                tracing::info!(stage = "session", ended_by = %ending, ended_epoch = epoch, "the core ended the subscription; reading the session again");
                                resync_pace = resyncs
                                    .session_ended(web_time::Instant::now(), Cause::Core(reason));
                                ended_by = Some(ending);
                                ended_epoch = Some(epoch);
                                resync = true;
                                break;
                            }
                            Some(catch_up::End::Stopped { ending, resync: again }) => {
                                if let Some((ending, epoch)) = ending {
                                    tracing::info!(stage = "session", ended_by = %ending, ended_epoch = epoch, "the core ended the subscription; reading the session again");
                                    ended_by = Some(ending);
                                    ended_epoch = Some(epoch);
                                }
                                // A restart that was announced, or a connection that is gone,
                                // is not read again here: the loss below tells which it was.
                                if again {
                                    resync_pace = resyncs
                                        .session_ended(web_time::Instant::now(), Cause::Ended);
                                }
                                resync = again;
                                break;
                            }
                            None => {}
                        }
                        for thread in applied.reminders {
                            history::refresh_for_reminder(&client, &shared, &ctx, thread).await;
                        }
                        for thread in applied.invalidated {
                            history::refresh_for_renumbering(&client, &shared, &ctx, thread).await;
                        }
                    }
                    action = actions.recv() => {
                        let Some(action) = action else { data.stop(&shared, &ctx).await; discard_unused(&client, &shared).await; release_own(&client, &shared).await; return };
                        if matches!(action, Action::Reconnect) {
                            // No reconnecting while an update holds the core start.
                            if shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).update.running() { continue; }
                            reconnect_requested = true;
                            break 'session;
                        }
                        if matches!(action, Action::Shutdown) { data.stop(&shared, &ctx).await; discard_unused(&client, &shared).await; release_own(&client, &shared).await; update_session.ended(&shared, &ctx, launcher.config().config_dir()); return; }
                        let action = match dispatch_live_action(&client, &stream, &shared, &ctx, &mut uncertain, action).await {
                            Dispatched::Done => continue,
                            Dispatched::StopTargetChanged => {
                                // Nothing was stopped and nothing is sent again: the session is
                                // read again on this connection, so what is shown (and the target
                                // of the next Stop) is what the core holds now.
                                resync_pace = resyncs.session_ended(
                                    web_time::Instant::now(),
                                    Cause::StopTargetChanged,
                                );
                                update(&shared, &ctx, |s| s.begin_resync(web_time::Instant::now()));
                                resync = true;
                                break;
                            }
                            Dispatched::Forward(action) => *action,
                        };
                        match action {
                            Action::CleanStop { projection, observation } => {
                                let followup = observation.is_some();
                                if followup
                                    && let Some((watch, epoch)) = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).update.primary.clone()
                                {
                                    stop.adopt_primary(watch, epoch);
                                }
                                let current = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).projection == projection;
                                let result = if current {
                                    stop.submit(&client, observation).await
                                } else {
                                    Err("The confirmation belongs to a previous session.".into())
                                };
                                update(&shared, &ctx, |s| match result {
                                    Ok(()) => s.clean_stop.waiting(),
                                    Err(error) => s.clean_stop.refuse(error, followup),
                                });
                            }
                            Action::Update(action) => {
                                super::update::actor::handle(
                                    action,
                                    super::update::actor::Context {
                                        client: &client,
                                        shared: &shared,
                                        ctx: &ctx,
                                        launcher: &launcher,
                                        session: &mut update_session,
                                        flow: &mut update_flow,
                                    },
                                )
                                .await;
                            }
                            Action::Html(action) => match action {
                                html_artifact::HtmlAction::Read(scope, artifact) => {
                                    // A read the feature has already given up is not started.
                                    let live = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).features.html_live(scope);
                                    if live
                                        && let Some(displaced) = html.start(&client, scope, artifact)
                                    {
                                        // The Open took the slot: the snapshot is told in the
                                        // same turn and never waits for a completion that cannot come.
                                        update(&shared, &ctx, |s| s.features.html_read(displaced, Err(html_artifact::HtmlReadError::Replaced)));
                                    }
                                }
                                html_artifact::HtmlAction::Snapshot(scope, artifact) => {
                                    update(&shared, &ctx, |s| start_html_snapshot(s, &mut html, &client, scope, artifact));
                                }
                                html_artifact::HtmlAction::Cancel(scope) => html.cancel(scope),
                            },
                            Action::Data(action) => data.handle(action, &endpoint, &client, &shared, &ctx).await,
                            action @ (Action::History(..) | Action::Receipts(_) | Action::ShellOutput { .. } | Action::Body(_) | Action::ApprovalInput(_) | Action::QuestionContext { .. } | Action::OldQuestions { .. } | Action::ReadClickTarget(_)) => read_forwarded(&client, &shared, &ctx, action).await,
                            Action::Upload { project, thread, file } => {
                                update(&shared, &ctx, |s| {
                                    let draft = s.attachment_draft(project, thread.as_str(), file);
                                    if draft.reference.is_none() && !draft.uncertain { draft.uploading = true; }
                                });
                            }
                            Action::Web(_) => tracing::debug!("an action of the browser reached the desktop's connection"),
                            Action::Command { .. } | Action::Feature(_) | Action::Reconnect | Action::Shutdown => unreachable!(),
                        }
                    }
                }
            }
            // `closed()` and what the core queued before it closed (its goodbye,
            // the evidence of a restart) can both be ready, and the select may pick
            // the close. Read what already arrived before deciding how the core
            // was lost.
            if !resync {
                while let Ok(Some(events)) =
                    tokio::time::timeout(std::time::Duration::ZERO, stream.next_ready()).await
                {
                    update(&shared, &ctx, |s| {
                        orderly |= catch_up::apply_events(s, events);
                    });
                }
            }
        }
        resyncs.reset();
        update_session.ended(&shared, &ctx, launcher.config().config_dir());
        // An update this window started goes on whatever happened to this connection: it holds
        // the core start, and what it does next is its own (see `update::flow`).
        let mut intentional_stop = false;
        let mut connect_now = false;
        match update_wait(update_flow.take(), &mut actions, &shared, &ctx).await {
            UpdateOutcome::Normal => {}
            UpdateOutcome::Paused => intentional_stop = true,
            UpdateOutcome::Connect => {
                intentional_stop = true;
                connect_now = true;
            }
            UpdateOutcome::Stop => {
                data.stop(&shared, &ctx).await;
                discard_unused(&client, &shared).await;
                release_own(&client, &shared).await;
                return;
            }
        }
        // Read before the features are disconnected: only the core's own evidence
        // of a restart counts, never the loss of the connection alone.
        if !intentional_stop {
            update(&shared, &ctx, |s| {
                stop.drain_facts(
                    &mut s.clean_stop,
                    matches!(
                        client.connection_state(),
                        workbench_client::ConnectionState::Closed(_)
                    ),
                );
                intentional_stop = s.clean_stop.suppress_relaunch();
            });
        }
        orderly |= intentional_stop;
        #[cfg(target_os = "linux")]
        let evidence = (!reconnect_requested && !intentional_stop)
            .then(|| {
                let epoch = client.server_hello().instance_epoch;
                let now = core_launcher::handoff::diagnostics::reconnect::clock_now();
                shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .features
                    .planned_restart(epoch, now)
            })
            .flatten();
        #[cfg(target_os = "linux")]
        let planned = evidence.is_some();
        #[cfg(not(target_os = "linux"))]
        let planned = false;
        // Lost for real, with neither the core's goodbye nor restart evidence:
        // EOF alone is not a restart, but it is not an orderly stop either. A
        // subscription the core ended without a goodbye is the same loss even
        // while the connection still stands: nothing else will read the session.
        let abnormal = !reconnect_requested
            && !planned
            && !orderly
            && (ended_by.is_some()
                || matches!(
                    client.connection_state(),
                    workbench_client::ConnectionState::Closed(_)
                ));
        let closed = match client.connection_state() {
            workbench_client::ConnectionState::Closed(error) => Some(error),
            workbench_client::ConnectionState::Connected => None,
        };
        let session = session_at.map_or(std::time::Duration::ZERO, |at| at.elapsed());
        episode.session_ended(
            web_time::Instant::now(),
            &SessionEnd {
                transport: closed.as_ref(),
                session,
                orderly,
                planned_restart: planned,
                reconnect_requested,
                resync,
                abnormal,
                ended_by: ended_by.as_deref(),
                ended_epoch,
            },
        );
        data.stop(&shared, &ctx).await;
        update(&shared, &ctx, |s| {
            s.disconnect();
            // However the session ended before a projection was installed, the
            // wait for it is over: the splash shows the status, not progress.
            if !reconnect_requested {
                s.launch.failed();
            }
            if intentional_stop && !connect_now {
                s.status =
                    "Automatic core connection is paused. Use Reconnect to connect or start again."
                        .into();
                s.status_detail = None;
            } else if !orderly
                && !planned
                && let Some(error) = &closed
            {
                s.status_detail.get_or_insert_with(|| error.to_string());
            }
        });
        if intentional_stop {
            if !reconnect_requested
                && !connect_now
                && !wait_after_own_stop(&mut actions, &shared, &ctx).await
            {
                return;
            }
            start = true;
            auto.allow_start();
            continue;
        }
        // Work queued for the lost session must not leak into the next one.
        // In particular, never replay a queued command, or duplicate a first
        // history page that the new projection will ask for itself.
        while let Ok(action) = actions.try_recv() {
            match action {
                Action::Shutdown => return,
                Action::Reconnect => reconnect_requested = true,
                action => refuse_while_disconnected(&shared, &ctx, action),
            }
        }
        if actions.is_closed() {
            return;
        }
        if reconnect_requested {
            start = true;
            auto.allow_start();
            continue;
        }
        #[cfg(target_os = "linux")]
        if let Some(evidence) = evidence {
            match wait_for_successor(&launcher, &evidence, &mut actions, &shared, &ctx).await {
                Waited::Next(next) => {
                    successor = Some(*next);
                    continue;
                }
                Waited::Reconnect => {
                    start = true;
                    auto.allow_start();
                    continue;
                }
                Waited::Stop => return,
                Waited::Failed => {}
            }
        }
        if abnormal {
            // A core that still answers lost only the connection: reconnecting
            // starts nothing and spends no crash budget, so it is not held to
            // the allowance meant for a core that keeps dying, only paced.
            let probed =
                match probe_live_core(&launcher, (&auto, &episode), &mut actions, &shared, &ctx)
                    .await
                {
                    Probed::Done(probed) => probed,
                    Probed::Reconnect => {
                        start = true;
                        auto.allow_start();
                        continue;
                    }
                    Probed::Stop => return,
                };
            match probed {
                Ok(Some(core)) => {
                    let delay = live_backoff.next_delay(session);
                    tracing::info!(
                        stage = "live-core",
                        live_attempt = live_backoff.attempts(),
                        crash_budget_attempts_in_window = auto.used(web_time::Instant::now()),
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        since_loss_ms = ?episode.since_loss_ms(web_time::Instant::now()),
                        "the core is still running; reconnecting to it"
                    );
                    update(&shared, &ctx, |s| {
                        s.status = auto_reconnect::reconnecting_live(delay)
                    });
                    match pause_for_reconnect(delay, &mut actions, &shared, &ctx).await {
                        Paused::Elapsed => {
                            live = Some(core);
                            continue;
                        }
                        Paused::Reconnect => {
                            start = true;
                            auto.allow_start();
                            continue;
                        }
                        Paused::Stop => return,
                    }
                }
                Ok(None) => tracing::info!(
                    stage = "live-core",
                    crash_budget_attempts_in_window = auto.used(web_time::Instant::now()),
                    "no running core answered; the start is left to the crash budget"
                ),
                Err(error) => tracing::info!(
                    stage = "live-core",
                    crash_budget_attempts_in_window = auto.used(web_time::Instant::now()),
                    %error,
                    "the running core could not be probed; the start is left to the crash budget"
                ),
            }
            match auto.attempt(web_time::Instant::now()) {
                Some(attempt) => {
                    tracing::warn!(
                        stage = "auto-reconnect",
                        attempt,
                        limit = auto_reconnect::MAX_ATTEMPTS,
                        since_loss_ms = ?episode.since_loss_ms(web_time::Instant::now()),
                        "automatic reconnect attempt"
                    );
                    update(&shared, &ctx, |s| {
                        s.status = auto_reconnect::retrying(attempt)
                    });
                    start = true;
                    let delay = live_backoff.next_delay(session);
                    match pause_for_reconnect(delay, &mut actions, &shared, &ctx).await {
                        Paused::Elapsed => (),
                        Paused::Reconnect => auto.allow_start(),
                        Paused::Stop => return,
                    }
                    continue;
                }
                None => {
                    tracing::warn!(
                        stage = "auto-reconnect",
                        limit = auto_reconnect::MAX_ATTEMPTS,
                        since_loss_ms = ?episode.since_loss_ms(web_time::Instant::now()),
                        "automatic starts paused; continuing connect-only"
                    );
                    update(&shared, &ctx, |s| s.status = auto_reconnect::gave_up());
                }
            }
        } else if orderly && !planned {
            update(&shared, &ctx, |s| s.status = auto_reconnect::orderly_stop());
        }
        auto.connect_only();
        let delay = live_backoff.next_delay(session);
        match pause_for_reconnect(delay, &mut actions, &shared, &ctx).await {
            Paused::Elapsed => (),
            Paused::Reconnect => {
                start = true;
                auto.allow_start();
            }
            Paused::Stop => return,
        }
    }
}

/// A session read from a core: the subscription, what the core offers and the
/// snapshot the projection is rebuilt from.
struct Opened<S = Subscription> {
    stream: S,
    capabilities: Vec<workbench_protocol::handshake::Capability>,
    cache: Cache,
    delivered: Vec<UiEvent>,
}

enum OpenFailed {
    /// No subscription: the connection is of no use.
    Subscribe(String),
    /// The snapshot did not settle, and nothing says another read would.
    Snapshot(String),
    /// The core ended the subscription while the snapshot was paged; what it
    /// sent first, its ending last.
    Ended(Vec<EventEnvelope>),
    /// The cut could not be completed; a new one on this connection can.
    Resync(Cause),
}

/// How [`open_refusing`] ended.
enum Opening<S = Subscription> {
    Done(Box<Result<Opened<S>, OpenFailed>>),
    Reconnect,
    Stop,
}

/// [`open_session`], answering the window's actions meanwhile when `refusing`: a cut that
/// is being replaced is still on screen, and nothing may be sent on its authority (an
/// answer, an approval, a body read) once the new one is installed. Each is refused and
/// the input it came from kept, as in a pause between two reads; Reconnect and Shutdown
/// are heard. Dropping the read on either releases its subscription.
async fn open_refusing<C: CoreLink>(
    client: &C,
    progress: &reread::Progress,
    refusing: bool,
    actions: &mut mpsc::Receiver<Action>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> Opening<C::Subscription> {
    let open = open_session(client, progress);
    tokio::pin!(open);
    loop {
        tokio::select! {
            opened = &mut open => return Opening::Done(Box::new(opened)),
            action = actions.recv(), if refusing => match action {
                None | Some(Action::Shutdown) => return Opening::Stop,
                Some(Action::Reconnect) => return Opening::Reconnect,
                Some(action) => refuse_while_disconnected(shared, ctx, action),
            },
        }
    }
}

/// Subscribe and read the snapshot. `progress` says whether the client's send queue accepted
/// the subscribe (the first poll of the request does the queuing before anything awaits, and
/// a request refused there is ready with its error at once) and what the read took so far,
/// also after this future is dropped.
async fn open_session<C: CoreLink>(
    client: &C,
    progress: &reread::Progress,
) -> Result<Opened<C::Subscription>, OpenFailed> {
    let subscribe = client.subscribe(Subscribe {
        scope: SubscriptionScope::AllWithSystemStats,
        after: None,
    });
    tokio::pin!(subscribe);
    let mut first = true;
    let subscribed = std::future::poll_fn(|cx| {
        let polled = subscribe.as_mut().poll(cx);
        if std::mem::take(&mut first) && !matches!(polled, std::task::Poll::Ready(Err(_))) {
            progress.accept();
        }
        polled
    })
    .await;
    let mut stream = subscribed.map_err(|e| OpenFailed::Subscribe(e.to_string()))?;
    let capabilities = client.server_hello().capabilities.clone();
    let (cache, delivered, _) = snapshot_delivering(client, &mut stream, progress)
        .await
        .map_err(|fault| match fault {
            SnapshotFault::Failed(error) => OpenFailed::Snapshot(error),
            SnapshotFault::Ended(events, read) => {
                progress.set(read);
                OpenFailed::Ended(events)
            }
            SnapshotFault::Resync(cause, read) => {
                progress.set(read);
                OpenFailed::Resync(cause)
            }
        })?;
    Ok(Opened {
        stream,
        capabilities,
        cache,
        delivered,
    })
}

/// Whether a read of the session that ended is to be done again on this connection,
/// and why. Only a stable transport qualifies: the core's own `ResyncRequired` (not its
/// goodbye, not a restart it announced), the local buffer overflowing and a page query
/// refused as stale. Everything else keeps the handling it had.
#[cfg(not(target_arch = "wasm32"))]
fn resyncable(
    failure: &OpenFailed,
    client: &WorkbenchClient,
    shared: &Arc<Mutex<Shared>>,
) -> Option<Cause> {
    if !stands(client, shared) {
        return None;
    }
    match failure {
        OpenFailed::Resync(cause) => Some(*cause),
        OpenFailed::Ended(events) => match events.last()?.event {
            UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => {
                Some(Cause::Core(reason))
            }
            _ => None,
        },
        OpenFailed::Subscribe(_) | OpenFailed::Snapshot(_) => None,
    }
}

/// The same test for a read in a running session and one in the snapshot: the transport
/// stands and the core has not announced a restart (that is the restart wait's, not a
/// resync's).
#[cfg(not(target_arch = "wasm32"))]
fn stands(client: &WorkbenchClient, shared: &Arc<Mutex<Shared>>) -> bool {
    matches!(
        client.connection_state(),
        workbench_client::ConnectionState::Connected
    ) && !planned_restart_seen(client, shared)
}

/// [`stands`] on a state that is already locked.
#[cfg(not(target_arch = "wasm32"))]
fn stands_in(client: &WorkbenchClient, state: &Shared) -> bool {
    matches!(
        client.connection_state(),
        workbench_client::ConnectionState::Connected
    ) && !planned_restart_in(client, state)
}

/// The core's own evidence that it is restarting on purpose.
#[cfg(target_os = "linux")]
#[cfg(not(target_arch = "wasm32"))]
fn planned_restart_seen(client: &WorkbenchClient, shared: &Arc<Mutex<Shared>>) -> bool {
    planned_restart_in(
        client,
        &shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

#[cfg(target_os = "linux")]
#[cfg(not(target_arch = "wasm32"))]
fn planned_restart_in(client: &WorkbenchClient, state: &Shared) -> bool {
    let epoch = client.server_hello().instance_epoch;
    let now = core_launcher::handoff::diagnostics::reconnect::clock_now();
    state.features.planned_restart(epoch, now).is_some()
}

#[cfg(not(target_os = "linux"))]
#[cfg(not(target_arch = "wasm32"))]
fn planned_restart_seen(_client: &WorkbenchClient, _shared: &Arc<Mutex<Shared>>) -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
#[cfg(not(target_arch = "wasm32"))]
fn planned_restart_in(_client: &WorkbenchClient, _state: &Shared) -> bool {
    false
}

#[cfg(target_os = "linux")]
enum Waited {
    Next(Box<(core_launcher::ConnectedCore, Opened)>),
    /// The person asked to reconnect by hand.
    Reconnect,
    /// The wait ended with the reason shown; nothing was started.
    Failed,
    Stop,
}

/// After a planned restart: wait for its successor, connect-only. Nothing here
/// starts a core, so the restart can neither be raced nor duplicated. The two
/// windows (120 s for the successor to be ready, 30 s to rebuild this session)
/// are the pure machine's; the session is read inside the second one. Whatever
/// the person does meanwhile is refused as for any lost connection.
#[cfg(target_os = "linux")]
async fn wait_for_successor(
    launcher: &core_launcher::Launcher,
    evidence: &workbench_client::restart::reconnect::PlannedEvidence,
    actions: &mut mpsc::Receiver<Action>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> Waited {
    use super::restart::text;
    use core_launcher::handoff::diagnostics::reconnect::{
        ReconnectError, ReconnectPolicy, Reconnected, Target, reconnect_after_planned_restart,
    };
    let target = launcher.connect_target();
    let connector = Target {
        target: &target,
        client: launcher.client_config(),
    };
    let waiting = reconnect_after_planned_restart(
        &connector,
        evidence,
        ReconnectPolicy::default(),
        |view| {
            update(shared, ctx, |s| {
                s.status = text::reconnect(view.stage, view.remaining);
            });
        },
        |core| async move {
            match open_session(&core.client, &reread::Progress::default()).await {
                Ok(opened) => Ok((core, opened)),
                Err(OpenFailed::Subscribe(error) | OpenFailed::Snapshot(error)) => Err(error),
                Err(OpenFailed::Ended(..)) => Err("the core ended the subscription".into()),
                Err(OpenFailed::Resync(..)) => Err("the snapshot could not be completed".into()),
            }
        },
    );
    tokio::pin!(waiting);
    let result = loop {
        tokio::select! {
            result = &mut waiting => break result,
            action = actions.recv() => match action {
                None | Some(Action::Shutdown) => return Waited::Stop,
                Some(Action::Reconnect) => return Waited::Reconnect,
                Some(action) => refuse_while_disconnected(shared, ctx, action),
            },
        }
    };
    match result {
        Ok(Reconnected::Successor { value, .. } | Reconnected::Predecessor { value }) => {
            Waited::Next(Box::new(value))
        }
        Err(error) => {
            update(shared, ctx, |s| {
                s.status = "Could not confirm the restart. Waiting for a running core…".into();
                s.status_detail = Some(match &error {
                    ReconnectError::Expired(stage) => text::expired(*stage).to_owned(),
                    _ => error.to_string(),
                });
            });
            Waited::Failed
        }
    }
}

/// Ask the core what became of every command whose reply was lost, never
/// resending any. What a feature's command came to is held (not delivered):
/// the snapshot that follows resets the features, and the reply has to come
/// after that reset.
async fn reconcile_uncertain(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    uncertain: &mut Vec<(RequestId, Pending)>,
    held: &mut Vec<HeldReply>,
) {
    for (request, pending) in std::mem::take(uncertain) {
        match client
            .query(Query::Projection(ProjectionQuery::GetCommandReceipt {
                request_id: request.clone(),
            }))
            .await
        {
            Ok(QueryReply::Projection(ProjectionReply::CommandReceipt(receipt))) => {
                match receipt.state {
                    CommandReceiptState::Applied { reply } => {
                        update(shared, ctx, |s| {
                            s.outcome_unknown.remove(request.as_str());
                            s.web_outbox
                                .accepted_request(&request, web_time::Instant::now());
                        });
                        match pending {
                            Pending::Feature { feature, tag } => held.push(HeldReply {
                                feature,
                                tag,
                                reply: FeatureReply::Command(Ok(reply)),
                            }),
                            pending => accepted(client, shared, ctx, reply, pending).await,
                        }
                    }
                    CommandReceiptState::Rejected { error } => update(shared, ctx, |s| {
                        s.outcome_unknown.remove(request.as_str());
                        let reason = error.to_string();
                        s.web_outbox.request_state(
                            &request,
                            super::web_shell::outbox::State::NotSent(reason.clone()),
                        );
                        match &pending {
                            Pending::Feature { feature, tag } => held.push(HeldReply {
                                feature: *feature,
                                tag: *tag,
                                reply: FeatureReply::Command(Err(FeatureError::new(&reason))),
                            }),
                            pending => pending.rejected(s, &reason),
                        }
                        s.status = pending.rejection_status(s, &reason);
                    }),
                    CommandReceiptState::Unknown => {
                        if let Pending::Branch { thread } = &pending {
                            // Creating a branch is named by its destination, so it is not
                            // asked about again: the projection settles it, or the person
                            // presses again and the core answers the same thread.
                            update(shared, ctx, |s| {
                                s.outcome_unknown.remove(request.as_str());
                                s.branching.unsettled(
                                    thread,
                                    format!(
                                        "The core could not confirm whether request {request} created the branch. Nothing was resent. Select “Branch from here” again to retry the same branch."
                                    ),
                                );
                                s.status = format!("Outcome unknown: {request}. Not resent.");
                            });
                            continue;
                        }
                        update(shared, ctx, |s| {
                            s.status = format!("Outcome unknown: {request}. Not resent.")
                        });
                        uncertain.push((request, pending));
                    }
                }
            }
            result => {
                update(shared, ctx, |s| {
                    s.status = format!(
                        "Could not check the receipt (not resent): {}",
                        failure_reason(&result)
                    )
                });
                uncertain.push((request, pending));
            }
        }
    }
}

pub(crate) fn feature_error(error: &ClientError) -> FeatureError {
    match error {
        // The core's own sentence says what to do; the client's
        // "core refused the request: InvalidRequest:" framing would bury it.
        ClientError::Server(server)
            if workbench_client::restart::view::protocol_mismatch_notice(error).is_some() =>
        {
            FeatureError::new(server.message.clone())
                .with_code(server.code)
                .with_retry(server.retry)
        }
        ClientError::Server(server) => {
            let message = workbench_client::restart::view::stop_unconfirmed_notice(error)
                .map_or_else(|| error.to_string(), str::to_owned);
            let mut failure = FeatureError::new(message)
                .with_code(server.code)
                .with_retry(server.retry);
            failure.restart_refusal = workbench_client::restart::view::refusal_reason(error);
            failure
        }
        _ => FeatureError::new(error.to_string()),
    }
}

const BINDING_VIEW_TIMEOUT: Duration = Duration::from_secs(30);

async fn feature_query(client: &impl CoreLink, query: Query) -> Result<QueryReply, FeatureError> {
    use workbench_protocol::namespaces::settings::SettingsQuery;
    let settings_view = matches!(
        query,
        Query::Settings(SettingsQuery::GetBindingSettings { .. })
    );
    let reply = client.query(query);
    let result = if settings_view {
        // The actor waits on queries in order. Bound all binding reads so an
        // earlier read cannot indefinitely block confirmation or recovery.
        crate::rt::timeout(BINDING_VIEW_TIMEOUT, reply)
            .await
            .map_err(|_| FeatureError::new("The settings view request timed out."))?
    } else {
        reply.await
    };
    result.map_err(|error| feature_error(&error))
}

/// Registers a card snapshot's read while its scope is still the one waited for. The check and
/// the registration are one step on the shared state, so a revocation cannot fall between them.
#[cfg(not(target_arch = "wasm32"))]
fn start_html_snapshot(
    s: &mut Shared,
    html: &mut html_artifact::HtmlArtifactReader,
    client: &WorkbenchClient,
    scope: html_artifact::HtmlReadScope,
    artifact: workbench_protocol::namespaces::artifacts::ArtifactRef,
) {
    reclaim_html(s, html);
    if !s.features.html_live(scope) {
        return;
    }
    if html.try_start_snapshot(client, scope, artifact) == html_artifact::SnapshotStart::Busy {
        s.features
            .html_read(scope, Err(html_artifact::HtmlReadError::Busy));
    }
}

/// Cancels the read in the reader's slot once nothing waits for it: a Cancel that found the
/// action queue full is not sent again.
#[cfg(not(target_arch = "wasm32"))]
fn reclaim_html(s: &Shared, html: &mut html_artifact::HtmlArtifactReader) {
    if let Some(scope) = html.held()
        && !s.features.html_live(scope)
    {
        html.cancel(scope);
    }
}

/// The outcome of the read reaches the Browser pane only while it is still the read it waits for.
/// A completion of another read (one already finished when its scope was replaced) is dropped: it
/// says nothing about the read that is waiting now.
#[cfg(not(target_arch = "wasm32"))]
fn deliver_html(s: &mut Shared, completion: html_artifact::HtmlReadCompletion) {
    let scope = completion.scope();
    if !s.features.html_live(scope) {
        return;
    }
    let result = completion.into_current(Some(scope));
    s.features.html_read(scope, result);
}

async fn send_feature(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    uncertain: &mut Vec<(RequestId, Pending)>,
    action: FeatureAction,
) {
    let FeatureAction {
        feature,
        tag,
        request,
    } = action;
    match request {
        FeatureRequest::Command(
            command @ Command::Browser(BrowserCommand::AcknowledgeRendererOperation { .. }),
        ) => {
            // If the core never receives the acknowledgement, the result
            // keeps its TTL. There is no user action to reconcile.
            let _ = client.command(command).await;
        }
        FeatureRequest::Command(command) => {
            send_command(
                client,
                shared,
                ctx,
                uncertain,
                command,
                Pending::Feature { feature, tag },
            )
            .await;
        }
        FeatureRequest::Query(query) => {
            shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .features
                .query_sending(feature, tag);
            let result = feature_query(client, query).await;
            update(shared, ctx, |s| {
                s.features.reply(feature, tag, FeatureReply::Query(result));
            });
        }
    }
}

/// What the window says when the core refused a Stop for what it was shown.
pub const STOP_TARGET_CHANGED: &str =
    "The run changed, so nothing was stopped. The latest state is shown.";

/// Whether the core refused the command as a Stop of a target that is not the one shown.
fn stop_target_changed(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Server(server)
            if server.details == Some(workbench_protocol::errors::ErrorDetails::StopTargetChanged)
    )
}

/// Send one command. A lost reply is reconciled after the next connect through
/// its receipt, never replayed. Returns whether the core refused it as a Stop of a target that
/// changed: nothing was stopped, and the caller reads the session again.
async fn send_command(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    uncertain: &mut Vec<(RequestId, Pending)>,
    command: Command,
    mut pending: Pending,
) -> bool {
    pending.watch(&command, shared);
    // A new command settles the notice of the last refused Stop.
    update(shared, ctx, |s| s.stop_notice = None);
    match client.command(command).await {
        Ok(reply) => accepted(client, shared, ctx, reply, pending).await,
        Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) => {
            uncertain.push((request_id.clone(), pending.clone()));
            update(shared, ctx, |s| {
                s.outcome_unknown.insert(request_id.to_string());
                if s.web_outbox.is_active()
                    && let Pending::Command {
                        draft: Some((thread, _)),
                        ..
                    } = &pending
                {
                    // The message waits in a bubble of its own, so the composer is free.
                    s.sending.remove(thread);
                    s.web_outbox.unconfirmed(thread, &request_id);
                }
                if let Pending::Command {
                    submission: Some(submission),
                    ..
                } = &pending
                {
                    s.web_outbox.desktop_unconfirmed(submission, &request_id);
                }
                if let Pending::Upload { thread, id, .. } = &pending
                    && let Some(draft) = s
                        .attachment_drafts
                        .get_mut(thread)
                        .into_iter()
                        .flatten()
                        .find(|draft| &draft.id == id)
                {
                    draft.uncertain = true;
                }
                s.status = format!(
                    "Outcome unknown: {request_id}. Its receipt is checked after reconnecting."
                );
                if let Pending::Command {
                    click: Some(click), ..
                } = &pending
                {
                    s.clicks.lost(click, s.projection);
                }
                if let Pending::Feature { feature, tag } = &pending {
                    s.features.reply(
                        *feature,
                        *tag,
                        FeatureReply::Command(Err(FeatureError::outcome_unknown(format!(
                            "OutcomeUnknown: {request_id}"
                        )))),
                    );
                }
            });
        }
        Err(e) => {
            let changed = stop_target_changed(&e);
            update(shared, ctx, |s| {
                let failure = feature_error(&e);
                s.status = pending.rejection_status(s, &failure.message);
                if changed {
                    s.status = STOP_TARGET_CHANGED.into();
                    s.refusal_notice = Some(STOP_TARGET_CHANGED.into());
                }
                if matches!(pending, Pending::Command { stop: true, .. }) {
                    s.stop_notice = Some(s.status.clone());
                }
                pending.rejected_with(s, failure);
            });
            return changed;
        }
    }
    false
}

/// A clean exit lets go of what only this client holds in the core (its preview tabs, and
/// with them its frame subscriptions). Nothing else is stopped: the runs, their tabs and the
/// core keep running, and a kill, which sends nothing, ends the same way after the core's own
/// grace. Best effort: an unanswered command is not retried.
#[cfg(not(target_arch = "wasm32"))]
async fn release_own(client: &impl CoreLink, shared: &Arc<Mutex<Shared>>) {
    let commands = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .features
        .release_commands();
    for command in commands {
        let _ = client.command(command).await;
    }
}

#[cfg(not(target_arch = "wasm32"))]
async fn discard_unused(client: &impl CoreLink, shared: &Arc<Mutex<Shared>>) {
    let images: Vec<_> = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .attachment_drafts
        .values()
        .flatten()
        .filter_map(|file| file.upload_id.clone())
        .collect();
    for image in images {
        let _ = client
            .command(Command::Conversation(
                ConversationCommand::DiscardAttachment {
                    attachment_id: image,
                },
            ))
            .await;
    }
}

async fn accepted(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    reply: CommandReply,
    pending: Pending,
) {
    let mut discarded = Vec::new();
    update(shared, ctx, |s| {
        let mut reply_error = None;
        if let Pending::Command {
            click: Some(click), ..
        } = &pending
        {
            s.clicks.answered(
                click,
                s.projection,
                web_time::Instant::now(),
                reply.run_id.clone(),
            );
        }
        let (draft, takes_files, elsewhere) = match pending {
            Pending::Command {
                draft,
                takes_files,
                elsewhere,
                continues,
                issued,
                submission,
                ..
            } => {
                if let Some(thread) = continues {
                    s.settle_continue(&thread, issued, None);
                }
                if let Some(submission) = submission {
                    s.web_outbox.accepted(&submission, web_time::Instant::now());
                }
                (draft, takes_files, elsewhere)
            }
            Pending::Feature { feature, tag } => {
                s.features
                    .reply(feature, tag, FeatureReply::Command(Ok(reply.clone())));
                (None, false, false)
            }
            Pending::Branch { thread } => {
                s.branching.created(&thread);
                (None, false, false)
            }
            Pending::Upload {
                thread,
                id,
                expected,
            } => {
                if let Some(workbench_protocol::commands::CommandResult::Conversation(result)) =
                    reply.result.as_deref()
                {
                    if let Some(file) = s
                        .attachment_drafts
                        .get_mut(&thread)
                        .into_iter()
                        .flatten()
                        .find(|file| file.id == id)
                    {
                        if let Err(error) = file.acknowledge(expected, result) {
                            file.uploading = false;
                            file.uncertain = false;
                            reply_error = Some(error);
                        }
                    } else {
                        match result {
                            ConversationResult::AttachmentBegun { upload_id, .. } => {
                                discarded.push(upload_id.clone())
                            }
                            ConversationResult::AttachmentFinished(reference) => {
                                discarded.push(reference.id.clone())
                            }
                            _ => {}
                        }
                    }
                } else {
                    if let Some(file) = s
                        .attachment_drafts
                        .get_mut(&thread)
                        .into_iter()
                        .flatten()
                        .find(|file| file.id == id)
                    {
                        file.uploading = false;
                        file.uncertain = false;
                    }
                    reply_error = Some("Attachment command returned no upload result".into());
                }
                (None, false, false)
            }
        };
        if let Some((thread, _)) = &draft {
            s.sending.remove(thread);
            // The thread exists in the core now: its screen is the thread's own from here,
            // wherever the person is. A refusal never gets here, so its draft stays a new one.
            // A command that created another thread leaves this one as it was.
            if !elsewhere {
                // The core lists the thread only after its reply (#2103).
                if let Some((project, _)) = s
                    .new_conversations
                    .iter()
                    .find(|(_, new)| new.as_str() == thread)
                    && !s.cache.threads.contains_key(thread.as_str())
                {
                    let project = project.clone();
                    s.awaiting_threads.insert(thread.clone(), project);
                }
                s.new_conversations.retain(|_, new| new.as_str() != thread);
                super::web_shell::drafts::forget_new_conversation(thread);
            }
        }
        if let Some((thread, _)) = &draft
            && takes_files
        {
            discarded.extend(
                s.drop_attachment_drafts(thread)
                    .into_iter()
                    .flatten()
                    .filter_map(|file| file.upload_id),
            );
        }
        if let Some((thread, revision)) = draft
            && let Some(draft) = s.drafts.get_mut(&thread)
            && draft.revision == revision
        {
            draft.clear();
        }
        s.status = reply_error.unwrap_or_else(|| {
            match reply.disposition {
                CommandDisposition::Accepted => "Accepted",
                CommandDisposition::AlreadyApplied => "Already applied",
            }
            .into()
        });
    });
    for id in discarded {
        // Discard never deletes committed files or replays user input.
        let _ = client
            .command(Command::Conversation(
                ConversationCommand::DiscardAttachment { attachment_id: id },
            ))
            .await;
    }
}

impl Pending {
    fn command(command: &Command, draft: Option<(String, u64)>) -> Self {
        if let Some(thread) = super::branches::target_of_command(command) {
            return Self::Branch {
                thread: thread.clone(),
            };
        }
        let elsewhere = match (command, &draft) {
            (
                Command::Conversation(ConversationCommand::CreateExecution(chat)),
                Some((thread, _)),
            ) => chat.thread.as_str() != thread,
            _ => false,
        };
        let (continues, explicit_continue) = match command {
            Command::Conversation(ConversationCommand::ContinueChat(chat)) => {
                (Some(chat.thread.as_str().to_owned()), true)
            }
            Command::Conversation(ConversationCommand::SendChat(chat)) => {
                (Some(chat.thread.as_str().to_owned()), false)
            }
            _ => (None, false),
        };
        Self::Command {
            draft,
            takes_files: takes_files(command) && !elsewhere,
            stop: matches!(command, Command::Execution(ExecutionCommand::StopChat(_))),
            submission: super::web_message(command).map(|(_, _, submission)| submission),
            elsewhere,
            continues,
            explicit_continue,
            issued: 0,
            click: None,
        }
    }

    /// Numbers a Continue or message in the order it is issued, for the desktop only. A browser
    /// tab keeps its own bubbles and receipts for this, so its commands carry nothing of it and
    /// create no Continue display. The check and the number are taken under one hold of the lock.
    fn issue(&mut self, shared: &Arc<Mutex<Shared>>) {
        let Self::Command {
            continues,
            explicit_continue,
            issued,
            ..
        } = self
        else {
            return;
        };
        if continues.is_none() {
            return;
        }
        let mut s = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if s.web_outbox.is_active() {
            *continues = None;
            *explicit_continue = false;
        } else {
            *issued = s.next_continue_issue();
        }
    }
}

impl Pending {
    /// Ties the command to the button that was pressed for it.
    fn watch(&mut self, command: &Command, shared: &Arc<Mutex<Shared>>) {
        let Self::Command { click, .. } = self else {
            return;
        };
        *click = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clicks
            .dispatch(command);
    }
}

/// Only a message carries the thread's files; a slash command sent from the
/// same composer leaves them for the next message.
fn takes_files(command: &Command) -> bool {
    matches!(
        command,
        Command::Conversation(
            ConversationCommand::SendChat(_) | ConversationCommand::CreateExecution(_)
        )
    )
}

fn next_upload(
    shared: &Arc<Mutex<Shared>>,
    uncertain: &[(RequestId, Pending)],
) -> Option<(Command, Pending)> {
    let state = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (thread, drafts) in &state.attachment_drafts {
        for draft in drafts {
            if uncertain.iter().any(|(_, pending)| matches!(pending, Pending::Upload { thread: pending_thread, id, .. } if pending_thread == thread && id == &draft.id)) { continue; }
            if let Some((command, expected)) = draft.next_command(thread) {
                return Some((
                    command,
                    Pending::Upload {
                        thread: thread.clone(),
                        id: draft.id.clone(),
                        expected,
                    },
                ));
            }
        }
    }
    None
}

/// The launcher's observer of one connect attempt, which also saves when each
/// startup step arrived.
#[cfg(not(target_arch = "wasm32"))]
fn logged_observer(
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
) -> impl Fn(core_launcher::LaunchStage) + Send + Sync {
    let observe = launch_progress::observer(shared, ctx);
    let attempted = web_time::Instant::now();
    let last = Mutex::new(None);
    move |stage| {
        if let core_launcher::LaunchStage::CoreStarting(step) = stage {
            let mut last = last
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.replace(step) != Some(step) {
                tracing::info!(
                    step = ?step,
                    since_attempt_ms = attempted.elapsed().as_millis() as u64,
                    "the core is starting"
                );
            }
        }
        observe(stage);
    }
}

/// What the window said before an attempt, to say again when the attempt found
/// no core after a starting one had answered.
#[cfg(not(target_arch = "wasm32"))]
struct WaitingNote {
    status: String,
    detail: Option<String>,
    launch: launch_progress::LaunchProgress,
}
#[cfg(not(target_arch = "wasm32"))]
impl WaitingNote {
    fn take(shared: &Arc<Mutex<Shared>>) -> Self {
        let state = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self {
            status: state.status.clone(),
            detail: state.status_detail.clone(),
            launch: state.launch.clone(),
        }
    }
    /// Only while the progress of a starting core is still what is shown.
    fn restore(self, shared: &Arc<Mutex<Shared>>, ctx: &egui::Context) {
        let changed = {
            let mut state = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.launch.is_core_starting() {
                return;
            }
            state.status = self.status;
            state.status_detail = self.detail;
            state.launch = self.launch;
            state.changed.clone()
        };
        changed.notify_waiters();
        ctx.request_repaint();
    }
}

/// How long a running core has to answer the probe that tells it from a dead one.
#[cfg(not(target_arch = "wasm32"))]
const LIVE_CORE_PROBE: std::time::Duration = std::time::Duration::from_secs(5);

enum Probed<T> {
    Done(T),
    /// The person asked to reconnect by hand while the probe ran.
    Reconnect,
    Stop,
}

/// Ask whether a core still answers, without making the window wait for the
/// answer: a person's reconnect or the window closing is taken at once.
async fn await_probe<T>(
    probe: impl std::future::Future<Output = T>,
    actions: &mut mpsc::Receiver<Action>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> Probed<T> {
    tokio::pin!(probe);
    loop {
        tokio::select! {
            probed = &mut probe => return Probed::Done(probed),
            action = actions.recv() => match action {
                None | Some(Action::Shutdown) => return Probed::Stop,
                Some(Action::Reconnect) => return Probed::Reconnect,
                Some(action) => refuse_while_disconnected(shared, ctx, action),
            },
        }
    }
}

/// Ask whether a core still answers after the connection to it was lost. A core that
/// answered Ready but whose endpoint record does not hold its epoch yet (the core rewrites
/// the record a moment after its projection invalidates) is alive: it is asked again after
/// the usual pace, connect-only, and neither takes an automatic attempt of the allowance
/// nor is attached to on the strength of the mismatch. Only when nothing answers, or the
/// probe fails, is the outcome the caller's to treat as a possibly dead core.
#[cfg(not(target_arch = "wasm32"))]
async fn probe_live_core(
    launcher: &core_launcher::Launcher,
    (auto, episode): (&AutoReconnect, &Episode),
    actions: &mut mpsc::Receiver<Action>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> Probed<Result<Option<core_launcher::ConnectedCore>, core_launcher::LaunchError>> {
    use core_launcher::Probe;
    let mut pace = LiveCoreBackoff::default();
    loop {
        let probed = match await_probe(
            launcher.probe_existing(LIVE_CORE_PROBE),
            actions,
            shared,
            ctx,
        )
        .await
        {
            Probed::Done(probed) => probed,
            Probed::Reconnect => return Probed::Reconnect,
            Probed::Stop => return Probed::Stop,
        };
        let (recorded, hello) = match probed {
            Ok(Probe::EpochMismatch { recorded, hello }) => (recorded, hello),
            Ok(Probe::Connected(core)) => return Probed::Done(Ok(Some(core))),
            Ok(Probe::NoCore) => return Probed::Done(Ok(None)),
            Err(error) => return Probed::Done(Err(error)),
        };
        let delay = pace.next_delay(std::time::Duration::ZERO);
        update(shared, ctx, |s| {
            s.status = auto_reconnect::awaiting_endpoint_record(delay);
        });
        tracing::info!(
            stage = "live-core",
            event = "endpoint-record-behind",
            recorded_epoch = recorded,
            hello_epoch = hello,
            probe = pace.attempts(),
            crash_budget_attempts_in_window = auto.used(web_time::Instant::now()),
            delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            since_loss_ms = ?episode.since_loss_ms(web_time::Instant::now()),
            "the core is running but its endpoint record has not caught up with its epoch; asking again, connect-only"
        );
        match pause_for_reconnect(delay, actions, shared, ctx).await {
            Paused::Elapsed => (),
            Paused::Reconnect => return Probed::Reconnect,
            Paused::Stop => return Probed::Stop,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
enum Paused {
    Elapsed,
    /// The person asked to reconnect by hand: the pace does not apply.
    Reconnect,
    Stop,
}

/// Wait out the reconnect pace while the window stays usable: whatever the
/// person does is refused as for any lost connection.
#[cfg(not(target_arch = "wasm32"))]
async fn pause_for_reconnect(
    delay: std::time::Duration,
    actions: &mut mpsc::Receiver<Action>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> Paused {
    let pace = tokio::time::sleep(delay);
    tokio::pin!(pace);
    loop {
        tokio::select! {
            () = &mut pace => return Paused::Elapsed,
            action = actions.recv() => match action {
                None | Some(Action::Shutdown) => return Paused::Stop,
                Some(Action::Reconnect) => return Paused::Reconnect,
                Some(action) => refuse_while_disconnected(shared, ctx, action),
            },
        }
    }
}

/// What the update this window started means for the connection that just ended.
#[cfg(not(target_arch = "wasm32"))]
enum UpdateOutcome {
    /// No update, or one that stopped nothing: the ordinary rules apply.
    Normal,
    /// The update ended and holds nothing: wait for a Reconnect.
    Paused,
    /// The current build was started again: connect to it.
    Connect,
    /// The window is closing.
    Stop,
}

/// Wait for the update to end, if there is one. The connection is gone, but the update is not:
/// it holds the launch guard and decides what happens next, and nothing here may connect or
/// start a core in the meantime.
#[cfg(not(target_arch = "wasm32"))]
async fn update_wait(
    flow: Option<super::update::actor::FlowHandle>,
    actions: &mut mpsc::Receiver<Action>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> UpdateOutcome {
    use super::update::flow::End;
    let Some(mut flow) = flow else {
        return UpdateOutcome::Normal;
    };
    loop {
        tokio::select! {
            end = &mut flow => return match end {
                Ok(End::Resume) => UpdateOutcome::Normal,
                Ok(End::Paused | End::Done) => UpdateOutcome::Paused,
                Ok(End::Connect) => UpdateOutcome::Connect,
                Ok(End::Closed) => UpdateOutcome::Stop,
                Err(error) if error.is_cancelled() => UpdateOutcome::Stop,
                Err(error) => {
                    tracing::error!(%error, "the update task failed");
                    UpdateOutcome::Paused
                }
            },
            action = actions.recv() => match action {
                None | Some(Action::Shutdown) => return UpdateOutcome::Stop,
                Some(Action::Reconnect) => {}
                Some(action) => refuse_while_disconnected(shared, ctx, action),
            },
        }
    }
}

/// An intentional stop has no reconnect pace: leave its result on screen
/// until the user explicitly reconnects or closes the window.
#[cfg(not(target_arch = "wasm32"))]
async fn wait_after_own_stop(
    actions: &mut mpsc::Receiver<Action>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> bool {
    loop {
        match actions.recv().await {
            None | Some(Action::Shutdown) => return false,
            Some(Action::Reconnect) => return true,
            Some(Action::CleanStop { .. }) => {}
            Some(action) => refuse_while_disconnected(shared, ctx, action),
        }
    }
}

/// Nothing is sent while there is no session: the action is refused and the
/// human input it came from is kept.
pub(super) fn refuse_while_disconnected(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    action: Action,
) {
    update(shared, ctx, |s| refuse_in(s, action));
}

/// Dispatch regular command and feature actions. Admitted actions that need
/// session-local resources are returned for the connection loop to handle.
async fn dispatch_live_action(
    client: &impl CoreLink,
    stream: &impl CoreSubscription,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    uncertain: &mut Vec<(RequestId, Pending)>,
    action: Action,
) -> Dispatched {
    let Some(action) = admit_live_action(stream, shared, ctx, action) else {
        return Dispatched::Done;
    };
    match action {
        Action::Command { command, draft } => {
            let mut pending = Pending::command(&command, draft);
            pending.issue(shared);
            if send_command(client, shared, ctx, uncertain, command, pending).await {
                return Dispatched::StopTargetChanged;
            }
        }
        Action::Feature(action) => send_feature(client, shared, ctx, uncertain, action).await,
        action => return Dispatched::Forward(Box::new(action)),
    }
    Dispatched::Done
}

/// What the connection loop does after [`dispatch_live_action`].
enum Dispatched {
    Done,
    /// A Stop was refused because its target changed: read the session again.
    StopTargetChanged,
    /// An admitted action that needs session-local resources.
    Forward(Box<Action>),
}

/// The reader can already know the subscription is over while `next` still
/// returns queued events. They retain their order (including restart evidence),
/// but the cut they describe must no longer authorize actions.
fn admit_live_action(
    stream: &impl CoreSubscription,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    action: Action,
) -> Option<Action> {
    let replaced = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .syncing();
    let ended = stream.end().is_some();
    if !ended && !replaced {
        return Some(action);
    }
    match action {
        // The reader knows the subscription is over, but the connection loop has not yet read
        // the events that say whether the session is read again or the connection is lost: a
        // read is not refused before then. A resync sends it after the install, and a loss
        // refuses it in `Shared::disconnect`.
        Action::Feature(read) if ended && matches!(read.request, FeatureRequest::Query(_)) => {
            update(shared, ctx, |s| s.held_queries.push(read));
        }
        action => refuse_while_disconnected(shared, ctx, action),
    }
    None
}

/// Install a new cut. When it replaces one that is still on screen (`replacing`), what the
/// window queued until now was made on that cut. The window queues under the shared lock (a
/// frame, effects included, is one hold of it), so nothing can be queued from the old cut
/// once this section holds it: those actions are refused here, input kept, and only then is
/// the new cut installed. A Reconnect or a Shutdown among them is not dropped: it is returned
/// (Shutdown first) for the caller to act on.
fn install(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    actions: &mut mpsc::Receiver<Action>,
    replacing: bool,
    held: Vec<HeldReply>,
    (cache, capabilities, delivered): (
        Cache,
        Vec<workbench_protocol::handshake::Capability>,
        Vec<UiEvent>,
    ),
) -> Option<Action> {
    let mut late = None;
    update(shared, ctx, |s| {
        while replacing && let Ok(action) = actions.try_recv() {
            match action {
                Action::Shutdown => late = Some(Action::Shutdown),
                Action::Reconnect if !matches!(late, Some(Action::Shutdown)) => {
                    late = Some(Action::Reconnect);
                }
                Action::Reconnect => {}
                action => refuse_in(s, action),
            }
        }
        s.begin_session(cache, capabilities, &delivered, held);
    });
    late
}

/// [`refuse_while_disconnected`] on a state that is already locked.
pub(super) fn refuse_in(s: &mut Shared, action: Action) {
    let say = matches!(&action, Action::Command { .. } | Action::Upload { .. });
    if let Action::Command { command, .. } = &action {
        s.clicks.unsent(command);
    }
    // A cut that is being replaced is not a lost connection: the person is told only that it was not sent.
    let (not_sent, reason) = if s.syncing() {
        (super::NOT_SENT_SYNCING, super::NOT_SENT_SYNCING)
    } else {
        (NOT_SENT, "disconnected")
    };
    {
        match action {
            Action::CleanStop { observation, .. } => s.clean_stop.refuse(
                if s.syncing() {
                    super::NOT_SENT_SYNCING.into()
                } else {
                    "The confirmation belongs to a closed connection.".into()
                },
                observation.is_some(),
            ),
            Action::Command {
                command,
                draft: Some((thread, _)),
            } => {
                s.sending.remove(&thread);
                s.web_unsent(&thread, not_sent);
                if let Some(submission) = s.desktop_bubble(&command) {
                    let why = if s.syncing() {
                        HELD_REREAD
                    } else {
                        HELD_DISCONNECTED
                    };
                    s.web_outbox.desktop_refused(&submission, why);
                }
            }
            Action::Command { command, .. } => {
                if let Some(thread) = super::branches::target_of_command(&command) {
                    s.branching.failed(thread, not_sent);
                }
            }
            Action::Upload {
                project,
                thread,
                file,
                ..
            } => {
                s.attachment_draft(project, thread.as_str(), file).uploading = false;
            }
            Action::History(thread, None, false) => s.cache.history_not_asked(thread.as_str()),
            // Not asked again in this projection: the card says the output is unavailable.
            Action::ShellOutput {
                projection,
                request,
            } => super::transcript_shell_output::refuse(
                s,
                projection,
                &super::transcript_shell_output::key_of_request(&request),
                "disconnected",
            ),
            // A read is not a disconnection while the cut is replaced: the connection stands, so
            // it is kept and sent once the new cut is installed (see `Shared::held_queries`).
            Action::Feature(action)
                if s.syncing() && matches!(action.request, FeatureRequest::Query(_)) =>
            {
                s.held_queries.push(action);
            }
            Action::Feature(action) => {
                // A read keeps its wording: only what the person did is "not sent".
                let reason = if matches!(action.request, FeatureRequest::Command(_)) {
                    reason
                } else {
                    "disconnected"
                };
                s.features.refuse(&action, reason);
            }
            Action::Html(
                html_artifact::HtmlAction::Read(scope, _)
                | html_artifact::HtmlAction::Snapshot(scope, _),
            ) => {
                s.features
                    .html_read(scope, Err(html_artifact::HtmlReadError::Cancelled));
            }
            Action::Data(action) if s.features.data.current(&action) => {
                s.features.data_notice(
                    action.feature,
                    action.tag,
                    super::features::data::DataNotice::Failed(FeatureError::new("disconnected")),
                );
            }
            // A browser tab that cannot reach the core does not send a message again.
            Action::Web(WebAction::Resend(request)) => s.web_outbox.resending(
                &request,
                false,
                Some("Not sent again: the core is not connected. Try again once it is.".into()),
            ),
            _ => (),
        }
        if say {
            s.status = not_sent.into();
        }
    }
}

fn failure_reason<T>(result: &Result<T, impl std::fmt::Display>) -> String {
    match result {
        Ok(_) => "unexpected reply".into(),
        Err(error) => error.to_string(),
    }
}

/// Reads the run a press was made on. Only the press learns the answer: the cache is left as the
/// events made it.
async fn click_read(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    read: super::click_ops::Reread,
) {
    use super::click_ops::Reading;
    let query = Query::Execution(ExecutionQuery::GetRun(read.run));
    let reading = match client.query(query).await {
        Ok(_) => Reading::Read,
        Err(ClientError::Server(refused)) if refused.code == ErrorCode::NotFound => {
            Reading::NotFound
        }
        Err(_) => Reading::Failed,
    };
    update(shared, ctx, |s| {
        s.clicks.reread(&read.target, read.seq, reading)
    });
}

/// The reads an admitted action asks of the core, on the connection that is live: a page of
/// history, receipts, a shell job's output, a message body, an approval's input and the lane
/// reports around a question. Shared by the desktop and the browser loops.
async fn read_forwarded(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    action: Action,
) {
    match action {
        Action::History(thread, run, older) => {
            history::read(client, shared, ctx, thread, run, older).await
        }
        Action::Receipts(thread) => queue::read_receipts(client, shared, ctx, thread).await,
        Action::ReadClickTarget(read) => click_read(client, shared, ctx, read).await,
        Action::ShellOutput {
            projection,
            request,
        } => shell_output::read(client, shared, ctx, projection, request).await,
        Action::Body(id) => {
            update(shared, ctx, |s| s.cache.body_retrying(id.as_str()));
            match body(client, id.clone()).await {
                Ok(text) => update(shared, ctx, |s| s.cache.body_read(id.as_str(), text)),
                Err(e) => update(shared, ctx, |s| {
                    s.cache.body_failed(id.as_str());
                    s.status = e;
                }),
            }
        }
        Action::ApprovalInput(approval) => {
            let mut offset = ByteOffset(0);
            let mut text = String::new();
            loop {
                let query = workbench_protocol::queries::GetApprovalInput {
                    approval_id: approval.id.clone(),
                    core_epoch: approval.core_epoch,
                    approval_revision: approval.revision,
                    offset,
                    max_bytes: 65536.min(client.server_hello().limits.max_body_chunk_bytes),
                };
                match client
                    .query(Query::Approvals(ApprovalsQuery::GetApprovalInput(query)))
                    .await
                {
                    Ok(QueryReply::Approvals(ApprovalsReply::ApprovalInput(chunk)))
                        if chunk.offset == offset
                            && chunk.approval_id == approval.id
                            && chunk.core_epoch == approval.core_epoch
                            && chunk.approval_revision == approval.revision =>
                    {
                        text.push_str(&chunk.text);
                        if text.len() > 1024 * 1024 {
                            break;
                        }
                        match chunk.next_offset {
                            Some(next) if next > offset => offset = next,
                            None => {
                                update(shared, ctx, |s| {
                                    s.cache
                                        .approval_inputs
                                        .insert(approval.id.to_string(), text);
                                });
                                break;
                            }
                            _ => break,
                        }
                    }
                    other => {
                        update(shared, ctx, |s| {
                            s.status = format!(
                                "Could not read the approval input: {}",
                                failure_reason(&other)
                            )
                        });
                        break;
                    }
                }
            }
        }
        Action::QuestionContext {
            thread,
            group,
            request,
            projection,
        } => {
            let query = workbench_protocol::namespaces::QuestionsQuery::GetQuestionGroupContext(
                workbench_protocol::namespaces::QuestionGroupContextQuery {
                    thread,
                    group_id: group.clone(),
                },
            );
            let found = match client.query(Query::Questions(query)).await {
                Ok(QueryReply::Questions(
                    workbench_protocol::namespaces::QuestionsReply::GroupContext(context),
                )) if context.group == group => super::cache::QuestionContext::Loaded {
                    request,
                    context: Box::new(context),
                },
                other => super::cache::QuestionContext::Failed {
                    request,
                    reason: failure_reason(&other),
                },
            };
            update(shared, ctx, |s| {
                s.question_context_answered(projection, &group, found)
            });
        }
        Action::OldQuestions {
            thread,
            group,
            projection,
        } => {
            let found = read_old_questions(client, thread, &group).await;
            update(shared, ctx, |s| {
                if s.projection == projection {
                    s.cache.old_questions.insert(group.to_string(), found);
                }
            });
        }
        _ => unreachable!("only reads are forwarded here"),
    }
}

/// The most pages of a thread's questions read to find those of one replaced group.
const OLD_QUESTION_PAGES: usize = 4;

/// The questions of `group`, read from the thread's whole list (answered and cancelled ones
/// included), in slot order. A group not found within the bound is a failed read.
async fn read_old_questions(
    client: &impl CoreLink,
    thread: ThreadId,
    group: &workbench_protocol::ids::QuestionGroupId,
) -> super::cache::OldQuestions {
    use workbench_protocol::namespaces::{QuestionsQuery, QuestionsReply};
    use workbench_protocol::queries::{PageRequest, PendingQuery};
    let mut found = Vec::new();
    let mut cursor = None;
    for _ in 0..OLD_QUESTION_PAGES {
        let query = QuestionsQuery::ListQuestions(PendingQuery {
            thread: Some(thread.clone()),
            pending_only: false,
            page: PageRequest {
                cursor: cursor.take(),
                limit: workbench_protocol::limits::MAX_PAGE_SIZE,
            },
        });
        match client.query(Query::Questions(query)).await {
            Ok(QueryReply::Questions(QuestionsReply::Questions(page))) => {
                found.extend(
                    page.items
                        .into_iter()
                        .filter(|question| &question.group.id == group),
                );
                cursor = page.next_cursor;
            }
            other => return super::cache::OldQuestions::Failed(failure_reason(&other)),
        }
        let complete = found
            .first()
            .is_some_and(|first| found.len() == first.group.size as usize);
        if complete || cursor.is_none() {
            break;
        }
    }
    if found.is_empty() {
        return super::cache::OldQuestions::Failed("the group is not listed".to_owned());
    }
    found.sort_by_key(|question| question.group.index);
    super::cache::OldQuestions::Loaded(found)
}

async fn body(client: &impl CoreLink, id: BodyId) -> Result<String, String> {
    let mut offset = ByteOffset(0);
    let mut text = String::new();
    loop {
        match client
            .query(Query::Projection(ProjectionQuery::ReadBody(ReadBody {
                body_id: id.clone(),
                offset,
                max_bytes: 65536.min(client.server_hello().limits.max_body_chunk_bytes),
            })))
            .await
        {
            Ok(QueryReply::Projection(ProjectionReply::Body(chunk)))
                if chunk.body_id == id && chunk.offset == offset =>
            {
                if text.len() + chunk.text.len() > 4 * 1024 * 1024 {
                    return Err("The message body is larger than 4 MiB (unsupported)".into());
                }
                text.push_str(&chunk.text);
                match chunk.next_offset {
                    Some(next) if next > offset => offset = next,
                    None => return Ok(text),
                    _ => return Err("body offset did not advance".into()),
                }
            }
            other => {
                return Err(format!(
                    "Could not read the message body: {}",
                    failure_reason(&other)
                ));
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Drive the same command/receipt paths that deliver refusals to the live UI.
    pub(in crate::core_client) async fn reject_command(
        shared: &Arc<Mutex<Shared>>,
        ctx: &egui::Context,
        command: Command,
        error: workbench_protocol::errors::WorkbenchError,
        via_receipt: bool,
    ) {
        use workbench_protocol::{
            envelope::{ReplyPayload, ReplyResult},
            queries::CommandReceipt,
        };

        let (client, mut core) = connect().await;
        let mut pending = Pending::command(&command, None);
        pending.issue(shared);
        let mut uncertain = Vec::new();
        let (_, request_id) = tokio::join!(
            send_command(&client, shared, ctx, &mut uncertain, command, pending),
            async {
                let request_id = core.recv_request().await.unwrap().request_id;
                if via_receipt {
                    core.close();
                } else {
                    core.reply(&request_id, ReplyResult::Error(error.clone()));
                }
                request_id
            },
        );
        if via_receipt {
            let (client, mut core) = connect().await;
            let mut held = Vec::new();
            tokio::join!(
                reconcile_uncertain(&client, shared, ctx, &mut uncertain, &mut held),
                async {
                    let query = core.recv_request().await.unwrap();
                    core.reply(
                        &query.request_id,
                        ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
                            ProjectionReply::CommandReceipt(CommandReceipt {
                                request_id,
                                state: CommandReceiptState::Rejected { error },
                            }),
                        ))),
                    );
                },
            );
        }
        assert!(uncertain.is_empty());
    }

    #[test]
    fn only_the_protocol_mismatch_refusal_is_shown_without_the_clients_framing() {
        use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
        const NOTICE: &str = "Workbench protocol mismatch: running core v2, restart target v3. A cold restart is required. Cleanly stop the running core, wait for it to exit, then cold-start the target build.";
        let mismatch = ClientError::Server(WorkbenchError::new(
            ErrorCode::InvalidRequest,
            NOTICE,
            RetryAdvice::Never,
        ));
        let shown = feature_error(&mismatch);
        assert_eq!(shown.message, NOTICE);
        assert_eq!(shown.code, Some(ErrorCode::InvalidRequest));
        assert_eq!(shown.retry, Some(RetryAdvice::Never));
        assert_eq!(
            shown.restart_refusal, None,
            "no generic advice is added to the confirmed sentence"
        );
        let other = ClientError::Server(WorkbenchError::new(
            ErrorCode::InvalidRequest,
            "restart target executable or handoff format is incompatible",
            RetryAdvice::Never,
        ));
        assert_eq!(feature_error(&other).message, other.to_string());
    }

    #[tokio::test(start_paused = true)]
    async fn a_binding_query_times_out_and_its_late_reply_is_not_used_for_the_next_query() {
        use workbench_protocol::{
            envelope::{ReplyPayload, ReplyResult},
            namespaces::settings::{
                BindingSettingsView, SettingsProblem, SettingsQuery, SettingsReply,
                SettingsRevision,
            },
        };
        let (client, mut core) = connect().await;
        let query = Query::Settings(SettingsQuery::GetBindingSettings { profile: None });
        let pending = {
            let client = client.clone();
            let query = query.clone();
            tokio::spawn(async move { feature_query(&client, query).await })
        };
        let late = core.recv_request().await.unwrap().request_id;
        tokio::time::advance(BINDING_VIEW_TIMEOUT - Duration::from_secs(1)).await;
        assert!(!pending.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            pending.await.unwrap().unwrap_err().message,
            "The settings view request timed out."
        );

        let view = |byte| {
            QueryReply::Settings(SettingsReply::BindingSettings(Box::new(
                BindingSettingsView::unavailable(
                    SettingsRevision::from_bytes(&[byte; 32]),
                    "default".into(),
                    SettingsProblem::InvalidConfig,
                ),
            )))
        };
        let (reply, ()) = tokio::join!(feature_query(&client, query), async {
            let current = core.recv_request().await.unwrap().request_id;
            assert_ne!(late, current);
            core.reply(&late, ReplyResult::Success(ReplyPayload::Query(view(1))));
            core.reply(&current, ReplyResult::Success(ReplyPayload::Query(view(2))));
        });
        let QueryReply::Settings(SettingsReply::BindingSettings(view)) = reply.unwrap() else {
            panic!("expected the binding view");
        };
        assert_eq!(view.revision, SettingsRevision::from_bytes(&[2; 32]));
    }

    // Given: a link that is not the WorkbenchClient but forwards to it
    // When: a helper reads through it
    // Then: the helper reaches the core only through the link's three requests
    #[tokio::test]
    async fn a_helper_reads_through_any_core_link() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use workbench_protocol::{
            envelope::{ReplyPayload, ReplyResult},
            namespaces::settings::{
                BindingSettingsView, SettingsProblem, SettingsQuery, SettingsReply,
                SettingsRevision,
            },
        };
        struct Counting {
            inner: WorkbenchClient,
            queries: AtomicUsize,
        }
        impl CoreLink for Counting {
            type Subscription = Subscription;

            async fn command(&self, command: Command) -> Result<CommandReply, ClientError> {
                self.inner.command(command).await
            }
            async fn query(&self, query: Query) -> Result<QueryReply, ClientError> {
                self.queries.fetch_add(1, Ordering::SeqCst);
                self.inner.query(query).await
            }
            async fn subscribe(
                &self,
                subscribe: workbench_protocol::events::Subscribe,
            ) -> Result<Subscription, ClientError> {
                self.inner.subscribe(subscribe).await
            }
            fn server_hello(&self) -> &workbench_protocol::handshake::ServerHello {
                self.inner.server_hello()
            }
        }
        let (client, mut core) = connect().await;
        let link = Counting {
            inner: client,
            queries: AtomicUsize::new(0),
        };
        let query = Query::Settings(SettingsQuery::GetBindingSettings { profile: None });
        let (reply, ()) = tokio::join!(feature_query(&link, query), async {
            let request = core.recv_request().await.unwrap().request_id;
            let view = BindingSettingsView::unavailable(
                SettingsRevision::from_bytes(&[3; 32]),
                "default".into(),
                SettingsProblem::InvalidConfig,
            );
            core.reply(
                &request,
                ReplyResult::Success(ReplyPayload::Query(QueryReply::Settings(
                    SettingsReply::BindingSettings(Box::new(view)),
                ))),
            );
        });
        assert!(matches!(
            reply.unwrap(),
            QueryReply::Settings(SettingsReply::BindingSettings(_))
        ));
        assert_eq!(link.queries.load(Ordering::SeqCst), 1);
    }

    // Given: a core that never answers the binding reads
    // When: as many of them time out as the connection allows unanswered, and one more is made
    // Then: each of the first times out on its own, and the one more ends the connection, which
    //       the usual reconnect replaces, instead of waiting for slots that nothing will free
    #[tokio::test(start_paused = true)]
    async fn binding_reads_the_core_never_answers_end_the_connection_at_its_limit() {
        let (client, mut core) = connect().await;
        let slots = client.server_hello().limits.max_in_flight_requests;
        let query = Query::Settings(
            workbench_protocol::namespaces::settings::SettingsQuery::GetBindingSettings {
                profile: None,
            },
        );
        for _ in 0..slots {
            let read = tokio::spawn({
                let client = client.clone();
                let query = query.clone();
                async move { feature_query(&client, query).await }
            });
            core.recv_request().await.unwrap();
            tokio::time::advance(BINDING_VIEW_TIMEOUT).await;
            assert_eq!(
                read.await.unwrap().unwrap_err().message,
                "The settings view request timed out."
            );
        }
        assert_eq!(
            client.connection_state(),
            workbench_client::ConnectionState::Connected
        );
        assert!(feature_query(&client, query).await.is_err());
        assert_eq!(
            client.connection_state(),
            workbench_client::ConnectionState::Closed(TransportError::Disconnected)
        );
    }

    #[tokio::test]
    async fn a_probe_of_the_core_does_not_hold_back_a_reconnect_or_the_window_closing() {
        let (tx, mut rx) = mpsc::channel(4);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let ctx = egui::Context::default();

        // A probe that never answers: a person's reconnect and the close are taken at once.
        tx.send(Action::Reconnect).await.unwrap();
        assert!(matches!(
            await_probe(std::future::pending::<u8>(), &mut rx, &shared, &ctx).await,
            Probed::Reconnect
        ));
        tx.send(Action::Shutdown).await.unwrap();
        assert!(matches!(
            await_probe(std::future::pending::<u8>(), &mut rx, &shared, &ctx).await,
            Probed::Stop
        ));

        // An answer that arrives is returned.
        let (answer, answered) = tokio::sync::oneshot::channel();
        answer.send(7u8).unwrap();
        match await_probe(async { answered.await.unwrap() }, &mut rx, &shared, &ctx).await {
            Probed::Done(value) => assert_eq!(value, 7),
            _ => panic!("the probe answered"),
        }
        drop(tx);
        assert!(matches!(
            await_probe(std::future::pending::<u8>(), &mut rx, &shared, &ctx).await,
            Probed::Stop
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn the_reconnect_pace_runs_out_with_time_and_a_manual_reconnect_ends_it_at_once() {
        let (tx, mut rx) = mpsc::channel(4);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let ctx = egui::Context::default();
        let pace = std::time::Duration::from_secs(30);

        // Nothing happens meanwhile: virtual time runs the pace out.
        assert!(matches!(
            pause_for_reconnect(pace, &mut rx, &shared, &ctx).await,
            Paused::Elapsed
        ));

        // A command sent meanwhile is refused (its input kept), and the pace still runs out.
        shared.lock().unwrap().sending.insert("t".into());
        tx.send(Action::Command {
            command: Command::Execution(
                workbench_protocol::namespaces::ExecutionCommand::StopChat(
                    workbench_protocol::commands::StopChat::root_only(
                        ThreadId::new("t").unwrap(),
                        RunId::new("run-1").unwrap(),
                    ),
                ),
            ),
            draft: Some(("t".into(), 1)),
        })
        .await
        .unwrap();
        assert!(matches!(
            pause_for_reconnect(pace, &mut rx, &shared, &ctx).await,
            Paused::Elapsed
        ));
        assert!(!shared.lock().unwrap().sending.contains("t"));

        // A person's reconnect, and the window closing, end it without waiting.
        tx.send(Action::Reconnect).await.unwrap();
        assert!(matches!(
            pause_for_reconnect(pace, &mut rx, &shared, &ctx).await,
            Paused::Reconnect
        ));
        tx.send(Action::Shutdown).await.unwrap();
        assert!(matches!(
            pause_for_reconnect(pace, &mut rx, &shared, &ctx).await,
            Paused::Stop
        ));
        drop(tx);
        assert!(matches!(
            pause_for_reconnect(pace, &mut rx, &shared, &ctx).await,
            Paused::Stop
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_waits_follow_virtual_time_and_keep_the_last_error() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        shared.lock().unwrap().status_detail = Some("last failure".into());
        let ctx = egui::Context::default();
        let (_tx, mut rx) = mpsc::channel(8);
        let paused =
            pause_for_reconnect(std::time::Duration::from_secs(30), &mut rx, &shared, &ctx);
        tokio::pin!(paused);
        let pending = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(paused.as_mut(), cx))
        })
        .await;
        assert!(pending.is_pending());
        tokio::time::advance(std::time::Duration::from_secs(29)).await;
        let pending = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(paused.as_mut(), cx))
        })
        .await;
        assert!(pending.is_pending());
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        assert!(matches!(paused.await, Paused::Elapsed));
        assert_eq!(
            shared.lock().unwrap().status_detail.as_deref(),
            Some("last failure")
        );
    }

    // Given: a branch being created when the connection is lost
    // Then: the command is refused with the reason shown at its footer, nothing is replayed,
    //       and pressing again names the same destination
    #[tokio::test(start_paused = true)]
    async fn a_branch_refused_while_disconnected_keeps_its_destination_for_the_retry() {
        use super::super::branches::{BranchRequest, Point, target_of_command};
        let (tx, mut rx) = mpsc::channel(4);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let request = BranchRequest {
            project: ProjectId::new("p").unwrap(),
            from: ThreadId::new("parent").unwrap(),
            parent: ThreadId::new("parent").unwrap(),
            point: Point {
                run: workbench_protocol::ids::RunId::new("run").unwrap(),
                context_len: workbench_protocol::wire::MessageCount(2),
            },
        };
        let command = shared
            .lock()
            .unwrap()
            .branching
            .begin(request.clone())
            .unwrap();
        let target = target_of_command(&command).unwrap().clone();
        tx.send(Action::Command {
            command,
            draft: None,
        })
        .await
        .unwrap();
        tx.send(Action::Reconnect).await.unwrap();
        assert!(matches!(
            pause_for_reconnect(
                std::time::Duration::from_secs(30),
                &mut rx,
                &shared,
                &egui::Context::default()
            )
            .await,
            Paused::Reconnect
        ));
        let mut state = shared.lock().unwrap();
        assert_eq!(
            state.branching.refusal(&request.parent, &request.point),
            Some(NOT_SENT)
        );
        let retry = state.branching.begin(request).unwrap();
        assert_eq!(target_of_command(&retry), Some(&target));
    }

    // Given: a branch whose reply was lost and whose receipt the core cannot give after the
    //        reconnect
    // Then: the receipt is not asked for again and nothing is resent; the same press names the
    //       same destination, and a projection that holds the thread settles it as created
    #[tokio::test]
    async fn a_branch_with_an_unknown_receipt_is_pressed_again_for_the_same_thread_or_settled_by_the_projection()
     {
        use super::super::branches::{BranchRequest, Point, target_of_command};
        use workbench_protocol::{
            envelope::{ReplyPayload, ReplyResult},
            queries::CommandReceipt,
        };
        let shared = Arc::new(Mutex::new(Shared::default()));
        let ctx = egui::Context::default();
        let (mut uncertain, mut held) = (Vec::new(), Vec::new());
        let request = BranchRequest {
            project: ProjectId::new("p").unwrap(),
            from: ThreadId::new("parent").unwrap(),
            parent: ThreadId::new("parent").unwrap(),
            point: Point {
                run: workbench_protocol::ids::RunId::new("run").unwrap(),
                context_len: workbench_protocol::wire::MessageCount(2),
            },
        };
        let (parent, point) = (request.parent.clone(), request.point.clone());
        let command = shared
            .lock()
            .unwrap()
            .branching
            .begin(request.clone())
            .unwrap();
        let target = target_of_command(&command).unwrap().clone();
        let pending = Pending::command(&command, None);

        let (client, mut core) = connect().await;
        let (_, request_id) = tokio::join!(
            send_command(&client, &shared, &ctx, &mut uncertain, command, pending),
            async {
                let request = core.recv_request().await.unwrap();
                core.close();
                request.request_id
            },
        );
        assert_eq!(uncertain.len(), 1);
        assert!(shared.lock().unwrap().branching.creating(&parent, &point));

        let (client, mut core) = connect().await;
        tokio::join!(
            reconcile_uncertain(&client, &shared, &ctx, &mut uncertain, &mut held),
            async {
                let asked = core.recv_request().await.unwrap();
                core.reply(
                    &asked.request_id,
                    ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
                        ProjectionReply::CommandReceipt(CommandReceipt {
                            request_id: request_id.clone(),
                            state: CommandReceiptState::Unknown,
                        }),
                    ))),
                );
            },
        );
        assert!(uncertain.is_empty(), "it is not asked about again");
        assert!(held.is_empty());
        {
            let mut state = shared.lock().unwrap();
            assert!(state.outcome_unknown.is_empty());
            assert!(!state.branching.creating(&parent, &point));
            let notice = state.branching.refusal(&parent, &point).unwrap();
            assert!(notice.contains(request_id.as_str()));
            assert!(notice.contains("Nothing was resent."));
            let retry = state.branching.begin(request.clone()).unwrap();
            assert_eq!(target_of_command(&retry), Some(&target));
        }

        // The projection that follows holds the thread: the branch is settled as created.
        let summary = serde_json::from_value(serde_json::json!({
            "id": target.as_str(), "project": "p", "title": "t", "state": "idle",
            "branch_origin": {
                "parent_thread": "parent",
                "point": {"source_run_id": "run", "context_len": "2"},
            },
            "revision": "1", "updated_at": "1",
        }))
        .unwrap();
        {
            let mut state = shared.lock().unwrap();
            state.cache.threads.insert(target.to_string(), summary);
            let state = &mut *state;
            state.branching.settle(&state.cache);
            assert_eq!(state.branching.take_created().unwrap().target, target);
            assert!(!state.branching.creating(&parent, &point));
            assert!(state.branching.refusal(&parent, &point).is_none());
        }
        drop(client);
        core.close();
        assert!(core.recv_request().await.is_none(), "nothing was resent");
    }
    #[tokio::test(start_paused = true)]
    async fn disconnect_keeps_unwritten_input_but_never_replays_queued_commands() {
        let (tx, mut rx) = mpsc::channel(4);
        let shared = Arc::new(Mutex::new(Shared::default()));
        shared.lock().unwrap().drafts.insert(
            "t".into(),
            super::super::Draft {
                text: "not written".into(),
                revision: 3,
                ..Default::default()
            },
        );
        shared.lock().unwrap().sending.insert("t".into());
        tx.send(Action::Command {
            command: Command::Execution(
                workbench_protocol::namespaces::ExecutionCommand::StopChat(
                    workbench_protocol::commands::StopChat::root_only(
                        ThreadId::new("t").unwrap(),
                        RunId::new("run-1").unwrap(),
                    ),
                ),
            ),
            draft: Some(("t".into(), 3)),
        })
        .await
        .unwrap();
        tx.send(Action::Upload {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t").unwrap(),
            file: crate::attachments::AttachmentFile {
                bytes: b"retained local bytes".to_vec(),
                ..crate::attachments::fixture_file()
            },
        })
        .await
        .unwrap();
        tx.send(Action::Reconnect).await.unwrap();
        assert!(matches!(
            pause_for_reconnect(
                std::time::Duration::from_secs(30),
                &mut rx,
                &shared,
                &egui::Context::default()
            )
            .await,
            Paused::Reconnect
        ));
        let state = shared.lock().unwrap();
        assert_eq!(state.drafts["t"].text, "not written");
        assert!(!state.sending.contains("t"));
        assert_eq!(
            state.attachment_drafts["t"][0].file.bytes,
            b"retained local bytes"
        );
        assert!(state.attachment_drafts["t"][0].reference.is_none());
    }

    #[tokio::test]
    async fn an_accepted_slash_command_clears_its_text_and_leaves_the_files() {
        use workbench_protocol::envelope::{ReplyPayload, ReplyResult};
        let shared = Arc::new(Mutex::new(Shared::default()));
        {
            let mut state = shared.lock().unwrap();
            state.drafts.insert(
                "t".into(),
                super::super::Draft {
                    text: "/compaction".into(),
                    revision: 2,
                    ..Default::default()
                },
            );
            state.sending.insert("t".into());
            state.attachment_draft(
                ProjectId::new("p").unwrap(),
                "t",
                crate::attachments::fixture_file(),
            );
        }
        let command = Command::Conversation(ConversationCommand::CompactChat(
            workbench_protocol::commands::ThreadTarget {
                thread: ThreadId::new("t").unwrap(),
            },
        ));
        let pending = Pending::command(&command, Some(("t".into(), 2)));
        let (client, mut core) = connect().await;
        let (ctx, mut uncertain) = (egui::Context::default(), Vec::new());
        tokio::join!(
            send_command(&client, &shared, &ctx, &mut uncertain, command, pending,),
            async {
                let request = core.recv_request().await.unwrap();
                core.reply(
                    &request.request_id,
                    ReplyResult::Success(ReplyPayload::Command(CommandReply::accepted())),
                );
            },
        );
        let state = shared.lock().unwrap();
        assert_eq!(state.drafts["t"].text, "");
        assert!(!state.sending.contains("t"));
        assert_eq!(state.attachment_drafts["t"].len(), 1);
    }

    // Given: new conversations of two projects, the first one's goal being created, and
    //          its text edited and a file added while the core had not answered
    // When: the core accepts the goal
    // Then: only that conversation stops being new, and the edit, the file and the other
    //       project's draft stay
    #[tokio::test]
    async fn an_accepted_first_goal_ends_only_its_own_new_conversation() {
        use workbench_protocol::envelope::{ReplyPayload, ReplyResult};
        let (project, thread) = (ProjectId::new("p").unwrap(), ThreadId::new("t").unwrap());
        let shared = Arc::new(Mutex::new(Shared::default()));
        {
            let mut state = shared.lock().unwrap();
            state
                .new_conversations
                .insert(project.clone(), thread.clone());
            state
                .new_conversations
                .insert(ProjectId::new("q").unwrap(), ThreadId::new("u").unwrap());
            state.drafts.insert(
                "t".into(),
                super::super::Draft {
                    text: "/goal ship it, and more".into(),
                    revision: 3,
                    ..Default::default()
                },
            );
            state.sending.insert("t".into());
            state.attachment_draft(project.clone(), "t", crate::attachments::fixture_file());
        }
        let command = Command::Conversation(ConversationCommand::CreateGoal(
            workbench_protocol::commands::SubmitGoal {
                project,
                thread,
                objective: "ship it".into(),
                references: vec![],
                constraints: vec![],
                delegation: None,
                thread_review: None,
            },
        ));
        let pending = Pending::command(&command, Some(("t".into(), 2)));
        let (client, mut core) = connect().await;
        let (ctx, mut uncertain) = (egui::Context::default(), Vec::new());
        tokio::join!(
            send_command(&client, &shared, &ctx, &mut uncertain, command, pending),
            async {
                let request = core.recv_request().await.unwrap();
                core.reply(
                    &request.request_id,
                    ReplyResult::Success(ReplyPayload::Command(CommandReply::accepted())),
                );
            },
        );
        let state = shared.lock().unwrap();
        let still_new: Vec<_> = state
            .new_conversations
            .keys()
            .map(ProjectId::as_str)
            .collect();
        assert_eq!(still_new, ["q"]);
        assert_eq!(state.drafts["t"].text, "/goal ship it, and more");
        assert!(!state.sending.contains("t"));
        assert_eq!(state.attachment_drafts["t"].len(), 1);
    }

    // Given: a new conversation whose composer sent /run, a Worker in another new thread,
    //          with a file pending
    // When: the core accepts it
    // Then: the draft is cleared and the file stays for the next message, and the
    //       conversation on screen is still new: only the thread the command created
    //       belongs to the core
    #[tokio::test]
    async fn an_accepted_background_run_leaves_the_new_conversation_on_screen() {
        use workbench_protocol::envelope::{ReplyPayload, ReplyResult};
        let project = ProjectId::new("p").unwrap();
        let shared = Arc::new(Mutex::new(Shared::default()));
        {
            let mut state = shared.lock().unwrap();
            state
                .new_conversations
                .insert(project.clone(), ThreadId::new("t").unwrap());
            state.drafts.insert(
                "t".into(),
                super::super::Draft {
                    text: "/run fix it".into(),
                    revision: 2,
                    ..Default::default()
                },
            );
            state.sending.insert("t".into());
            state.attachment_draft(project.clone(), "t", crate::attachments::fixture_file());
        }
        let command = Command::Conversation(ConversationCommand::CreateExecution(
            workbench_protocol::commands::SendChat {
                project,
                thread: ThreadId::new("background").unwrap(),
                submission_id: workbench_protocol::ids::SubmissionId::new("s").unwrap(),
                composer_role: workbench_protocol::commands::ComposerRole::Worker,
                text: "fix it".into(),
                skills: vec![],
                attachments: vec![],
                model_preference: None,
                fork_seed: None,
                thread_review: None,
            },
        ));
        let pending = Pending::command(&command, Some(("t".into(), 2)));
        let (client, mut core) = connect().await;
        let (ctx, mut uncertain) = (egui::Context::default(), Vec::new());
        tokio::join!(
            send_command(&client, &shared, &ctx, &mut uncertain, command, pending),
            async {
                let request = core.recv_request().await.unwrap();
                core.reply(
                    &request.request_id,
                    ReplyResult::Success(ReplyPayload::Command(CommandReply::accepted())),
                );
            },
        );
        let state = shared.lock().unwrap();
        let still_new: Vec<_> = state
            .new_conversations
            .values()
            .map(ThreadId::as_str)
            .collect();
        assert_eq!(still_new, ["t"]);
        assert_eq!(state.drafts["t"].text, "");
        assert!(!state.sending.contains("t"));
        assert_eq!(state.attachment_drafts["t"].len(), 1);
    }

    /// Remembers what the Browser pane was told about its page reads.
    struct HtmlProbe {
        waiting: html_artifact::HtmlReadScope,
        told: Arc<Mutex<Vec<html_artifact::HtmlReadScope>>>,
    }

    impl super::super::features::Feature for HtmlProbe {
        fn id(&self) -> FeatureId {
            FeatureId::Browser
        }
        fn title(&self) -> &'static str {
            "probe"
        }
        fn html_scope(&self) -> Option<html_artifact::HtmlReadScope> {
            Some(self.waiting)
        }
        fn html_read(
            &mut self,
            scope: html_artifact::HtmlReadScope,
            _result: Result<
                (
                    workbench_protocol::namespaces::artifacts::ArtifactRef,
                    Vec<u8>,
                ),
                html_artifact::HtmlReadError,
            >,
        ) {
            self.told.lock().unwrap().push(scope);
        }
    }

    /// The reads the Browser pane waits for, as a test sets them, and what it was told.
    #[derive(Clone, Default)]
    struct Waiting {
        open: Arc<Mutex<Option<html_artifact::HtmlReadScope>>>,
        snapshot: Arc<Mutex<Option<html_artifact::HtmlReadScope>>>,
        busy: Arc<Mutex<Vec<html_artifact::HtmlReadScope>>>,
    }

    impl super::super::features::Feature for Waiting {
        fn id(&self) -> FeatureId {
            FeatureId::Browser
        }
        fn title(&self) -> &'static str {
            "probe"
        }
        fn html_scope(&self) -> Option<html_artifact::HtmlReadScope> {
            *self.open.lock().unwrap()
        }
        fn html_snapshot_scope(&self) -> Option<html_artifact::HtmlReadScope> {
            *self.snapshot.lock().unwrap()
        }
        fn html_read(
            &mut self,
            scope: html_artifact::HtmlReadScope,
            result: Result<
                (
                    workbench_protocol::namespaces::artifacts::ArtifactRef,
                    Vec<u8>,
                ),
                html_artifact::HtmlReadError,
            >,
        ) {
            assert!(matches!(result, Err(html_artifact::HtmlReadError::Busy)));
            self.busy.lock().unwrap().push(scope);
        }
    }

    fn page_scope(tab: u64, kind: html_artifact::HtmlReadKind) -> html_artifact::HtmlReadScope {
        html_artifact::HtmlReadScope {
            connection: 1,
            selection: 1,
            tab,
            kind,
        }
    }

    fn some_page() -> workbench_protocol::namespaces::artifacts::ArtifactRef {
        workbench_protocol::namespaces::artifacts::ArtifactRef {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t").unwrap(),
            artifact_id: format!("artifact-{:032x}", 1),
            digest: "a".repeat(64),
        }
    }

    // Given: a card snapshot's read asked for by the pane
    // When: its turn in the connection comes while it is no longer waited for, while it is, and
    //       while another live read holds the reader
    // Then: the first never registers, the second does, and the third is told it was busy at once
    #[tokio::test]
    async fn a_snapshot_is_registered_only_while_it_is_waited_for() {
        use html_artifact::{HtmlArtifactReader, HtmlReadKind};
        let waiting = Waiting::default();
        let mut s = Shared::default();
        s.features.install(Box::new(waiting.clone()));
        let (client, _core) = connect().await;
        let mut reader = HtmlArtifactReader::default();
        let first = page_scope(1, HtmlReadKind::CardSnapshot);
        start_html_snapshot(&mut s, &mut reader, &client, first, some_page());
        assert_eq!(reader.held(), None);

        *waiting.snapshot.lock().unwrap() = Some(first);
        start_html_snapshot(&mut s, &mut reader, &client, first, some_page());
        assert_eq!(reader.held(), Some(first));

        // Another live read holds the reader: an Open.
        let open = page_scope(2, HtmlReadKind::PaneOpen);
        *waiting.open.lock().unwrap() = Some(open);
        let _ = reader.start(&client, open, some_page());
        let second = page_scope(3, HtmlReadKind::CardSnapshot);
        *waiting.snapshot.lock().unwrap() = Some(second);
        start_html_snapshot(&mut s, &mut reader, &client, second, some_page());
        assert_eq!(*waiting.busy.lock().unwrap(), [second]);
        assert_eq!(reader.held(), Some(open), "a live Open is kept");
    }

    // Given: the reader still holds a read nothing waits for, its Cancel lost to a full queue
    // When: the next snapshot's turn comes, or the connection comes round without one
    // Then: the read is reclaimed: the next snapshot starts without being told it was busy
    #[tokio::test]
    async fn a_read_nothing_waits_for_is_reclaimed_when_its_cancel_was_lost() {
        use html_artifact::{HtmlArtifactReader, HtmlReadKind};
        let waiting = Waiting::default();
        let mut s = Shared::default();
        s.features.install(Box::new(waiting.clone()));
        let (client, _core) = connect().await;
        let mut reader = HtmlArtifactReader::default();
        for (tab, kind) in [(1, HtmlReadKind::CardSnapshot), (2, HtmlReadKind::PaneOpen)] {
            // Given up: the pane waits for no read of this scope.
            let abandoned = page_scope(tab, kind);
            let _ = reader.start(&client, abandoned, some_page());
            let next = page_scope(tab + 10, HtmlReadKind::CardSnapshot);
            *waiting.snapshot.lock().unwrap() = Some(next);
            start_html_snapshot(&mut s, &mut reader, &client, next, some_page());
            assert_eq!(reader.held(), Some(next));

            *waiting.snapshot.lock().unwrap() = None;
            reclaim_html(&s, &mut reader);
            assert_eq!(reader.held(), None);
        }
        assert!(waiting.busy.lock().unwrap().is_empty());
    }

    // Given: the Browser pane waits for a new read, and the old read had already finished
    //        (its completion was dequeued) when the pane gave it up
    // When: the old completion is delivered, then the new one
    // Then: the old one says nothing to the pane (it must not end the new read as cancelled),
    //       and the new one reaches it
    #[tokio::test]
    async fn a_finished_read_of_an_old_scope_does_not_end_the_new_read() {
        use html_artifact::{HtmlArtifactReader, HtmlReadScope};
        let scope = |tab| HtmlReadScope {
            connection: 1,
            selection: 1,
            tab,
            kind: html_artifact::HtmlReadKind::PaneOpen,
        };
        let told = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::new(Mutex::new(Shared::default()));
        shared.lock().unwrap().features.install(Box::new(HtmlProbe {
            waiting: scope(2),
            told: told.clone(),
        }));
        let artifact = workbench_protocol::namespaces::artifacts::ArtifactRef {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t").unwrap(),
            artifact_id: format!("artifact-{:032x}", 1),
            digest: "a".repeat(64),
        };
        let (client, core) = connect().await;
        // The core goes away: every read ends at once, with an error.
        drop(core);
        let mut reader = HtmlArtifactReader::default();
        let _ = reader.start(&client, scope(1), artifact.clone());
        let old = reader.next().await;
        let _ = reader.start(&client, scope(2), artifact);
        let new = reader.next().await;
        let ctx = egui::Context::default();
        update(&shared, &ctx, |s| deliver_html(s, old));
        assert!(
            told.lock().unwrap().is_empty(),
            "the old completion was dropped"
        );
        update(&shared, &ctx, |s| deliver_html(s, new));
        assert_eq!(*told.lock().unwrap(), [scope(2)]);
    }

    /// Remembers what the features were told, in order.
    struct Probe(Arc<Mutex<Vec<String>>>);

    impl super::super::features::Feature for Probe {
        fn id(&self) -> FeatureId {
            FeatureId::Mcp
        }
        fn title(&self) -> &'static str {
            "probe"
        }
        fn reset(&mut self) {
            self.0.lock().unwrap().push("reset".into());
        }
        fn reply(&mut self, tag: u64, reply: FeatureReply) {
            let outcome = match reply {
                FeatureReply::Command(Ok(_)) => "applied",
                FeatureReply::Command(Err(e)) if e.outcome_unknown => "unknown",
                _ => "other",
            };
            self.0
                .lock()
                .unwrap()
                .push(format!("reply {tag} {outcome}"));
        }
    }

    pub(in crate::core_client) async fn connect()
    -> (WorkbenchClient, workbench_client::fake::FakeServer) {
        connect_epoch(7).await
    }

    pub(super) async fn connect_epoch(
        epoch: u64,
    ) -> (WorkbenchClient, workbench_client::fake::FakeServer) {
        connect_with_limits(epoch, Default::default()).await
    }

    pub(super) async fn connect_with_limits(
        epoch: u64,
        limits: workbench_protocol::handshake::WireLimits,
    ) -> (WorkbenchClient, workbench_client::fake::FakeServer) {
        use workbench_protocol::handshake::{
            ActivityCounts, BuildInfo, Capability, CoreState, CoreStatus, ProtocolVersion,
            ServerHello,
        };
        let hello = ServerHello {
            protocol_version: ProtocolVersion::CURRENT,
            capabilities: Capability::IMPLEMENTED.to_vec(),
            server_build: BuildInfo {
                name: "test".into(),
                version: "0".into(),
                revision: None,
            },
            core: workbench_protocol::ids::CoreIdentity::new("core-1").unwrap(),
            instance_epoch: workbench_protocol::wire::InstanceEpoch(epoch),
            limits,
            status: CoreStatus {
                tool_sandbox: workbench_protocol::handshake::ToolSandbox::Unavailable,
                state: CoreState::Ready,
                retention_reasons: vec![],
                running: ActivityCounts::default(),
            },
        };
        let (transport, mut core) = workbench_client::fake::FakeTransport::pair();
        let (client, _) = tokio::join!(
            async {
                WorkbenchClient::connect(transport, super::super::client_config())
                    .await
                    .unwrap()
            },
            core.handshake(&hello),
        );
        (client, core)
    }

    #[tokio::test]
    async fn a_resolved_feature_reply_survives_the_reset_after_reconnect_and_nothing_is_resent() {
        use workbench_protocol::{
            envelope::{ReplyPayload, ReplyResult, RequestBody},
            queries::CommandReceipt,
        };
        let log = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::new(Mutex::new(Shared::default()));
        shared
            .lock()
            .unwrap()
            .features
            .install(Box::new(Probe(log.clone())));
        let ctx = egui::Context::default();
        let (mut uncertain, mut held) = (Vec::new(), Vec::new());

        // The core receives the command and the connection drops before the reply.
        let (client, mut core) = connect().await;
        let command =
            Command::Execution(workbench_protocol::namespaces::ExecutionCommand::StopChat(
                workbench_protocol::commands::StopChat::root_only(
                    ThreadId::new("t").unwrap(),
                    RunId::new("run-1").unwrap(),
                ),
            ));
        let (_, request_id) = tokio::join!(
            send_command(
                &client,
                &shared,
                &ctx,
                &mut uncertain,
                command,
                Pending::Feature {
                    feature: FeatureId::Mcp,
                    tag: 5
                },
            ),
            async {
                let request = core.recv_request().await.unwrap();
                core.close();
                request.request_id
            },
        );
        assert_eq!(uncertain.len(), 1);
        assert_eq!(uncertain[0].0, request_id);
        assert_eq!(*log.lock().unwrap(), ["reply 5 unknown"]);

        // After reconnecting, the receipt is asked for; the outcome is held, not delivered.
        let (client, mut core) = connect().await;
        let (_, requests) = tokio::join!(
            reconcile_uncertain(&client, &shared, &ctx, &mut uncertain, &mut held),
            async {
                let request = core.recv_request().await.unwrap();
                core.reply(
                    &request.request_id,
                    ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
                        ProjectionReply::CommandReceipt(CommandReceipt {
                            request_id: request_id.clone(),
                            state: CommandReceiptState::Applied {
                                reply: CommandReply::accepted(),
                            },
                        }),
                    ))),
                );
                vec![request.body]
            },
        );
        assert!(uncertain.is_empty());
        assert_eq!(held.len(), 1);
        assert_eq!(*log.lock().unwrap(), ["reply 5 unknown"]);
        assert!(shared.lock().unwrap().outcome_unknown.is_empty());

        // The snapshot resets the features, and only then the held reply arrives.
        shared.lock().unwrap().begin_session(
            Cache::default(),
            vec![],
            &[],
            std::mem::take(&mut held),
        );
        assert_eq!(
            *log.lock().unwrap(),
            ["reply 5 unknown", "reset", "reply 5 applied"]
        );

        // The only thing sent on the new connection was the receipt query: the
        // command itself was never resent.
        drop(client);
        core.close();
        assert!(core.recv_request().await.is_none());
        assert!(matches!(
            requests.as_slice(),
            [RequestBody::Query(Query::Projection(
                ProjectionQuery::GetCommandReceipt { .. }
            ))]
        ));
    }
}
