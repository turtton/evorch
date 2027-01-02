//! Opt-in conversation-only desktop. This module does not open a database,
//! construct a runtime, read a sidebar, or own an agent lifecycle.
pub mod attachments;
mod attention;
pub mod auto_reconnect;
pub mod branches;
pub mod cache;
pub mod card_snapshots;
pub mod discord_cards;
// The clean stop and the disconnect log are of the desktop window.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
mod clean_stop;
mod click_ops;
mod close_confirm;
mod composing;
mod conversation_links;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
mod disconnect_log;
pub mod drawn;
mod find;
mod follow_end;
mod ref_chips;
mod reminders;
mod reread;
mod side_panes;
mod tab_close;
use crate::attachments::AttachmentFile;
pub use attachments::ClientAttachmentDraft;
pub mod connection;
pub mod conversation;
mod decisions;
pub mod features;
mod idle_countdown;
mod inline_live;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub mod launch_progress;
pub mod link;
pub mod live_compaction;
// The local panes are shown when the browser screen is connected (plan v3 C4).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub mod local;
#[cfg(target_os = "linux")]
mod local_preview;
#[cfg(all(not(target_os = "linux"), not(target_arch = "wasm32")))]
#[path = "local_preview_unsupported.rs"]
mod local_preview;
pub mod notifications;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub mod persistence;
mod questions;
pub mod run_tabs;
pub mod shell;
mod shell_jobs;
mod subagent_panes;
mod sync_band;
pub mod theme;
mod thread_search;
pub mod tool_activity;
mod transcript;

/// The local file the card of a finished `read` call shows (the end-to-end test of the history
/// projection reads it from what the projection produced).
#[cfg(feature = "test-support")]
pub use transcript::read_image::image_path as read_image_path;

/// Where the conversation log was drawn in the last pass, for the end-to-end tests.
#[cfg(feature = "test-support")]
pub fn conversation_log_rect(ctx: &egui::Context) -> Option<egui::Rect> {
    conversation::layout_probe::rect(ctx, conversation::layout_probe::Slot::Log)
}

/// Where the composer, the question dock and the lane card's references were drawn last, for
/// the end-to-end tests.
#[cfg(feature = "test-support")]
pub fn conversation_input_rects(ctx: &egui::Context) -> [Option<egui::Rect>; 3] {
    use conversation::layout_probe::{Slot, rect};
    [Slot::Composer, Slot::Dock, Slot::LaneRefs].map(|slot| rect(ctx, slot))
}
pub mod transcript_shell_output;
#[cfg(not(target_arch = "wasm32"))]
pub mod update;
pub mod web_shell;
use features::{FeatureFrame, FeatureView, Navigation, Selection};

use crate::ui_settings::KeyAction;
use connection::Action;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use workbench_client::ClientConfig;
use workbench_protocol::namespaces::ConversationCommand;
use workbench_protocol::views::RunPhase;
use workbench_protocol::{
    commands::*,
    handshake::{BuildInfo, Capability, LocalSurface},
    ids::*,
};

#[derive(Default)]
pub struct Draft {
    pub text: String,
    pub revision: u64,
    /// What a restored input carried that the person has to add again (E7).
    pub reattach: conversation::Reattach,
}

impl Draft {
    /// The draft is sent or dropped: no words, and nothing left to add again.
    pub fn clear(&mut self) {
        self.text.clear();
        self.revision += 1;
        self.reattach = conversation::Reattach::default();
    }
}

/// Why the page of a browser tab has to be reloaded: the UI it runs does not match the core it
/// is connected to. Nothing is sent to an incompatible core, and what the person typed is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadNotice {
    /// The core speaks another protocol version than this page.
    Incompatible { core: u32, page: u32 },
    /// The core is not the one the page first met (another build or identity, or it restarted),
    /// though it speaks the same protocol.
    CoreChanged,
}

enum TranscriptCut {
    Live,
    // The previous cut can still serve a different selection until this read settles.
    LiveWhileReading,
    Held(Option<transcript::branching::Pull>),
}

#[derive(Default)]
pub struct Shared {
    clean_stop: clean_stop::Panel,
    /// The Update tab and the update it runs (see `update`).
    #[cfg(not(target_arch = "wasm32"))]
    pub update: update::UpdateState,
    pub cache: cache::Cache,
    /// The last displayable cut, owned separately while a replacement transcript loads.
    pub previous_transcript: Option<cache::Cache>,
    /// The screen's selection, kept under the projection lock for cut replacement.
    pub selected_thread: Option<ThreadId>,
    last_ordinary_selection: Option<persistence::SavedSelection>,
    pub drafts: BTreeMap<String, Draft>,
    pub attachment_drafts: BTreeMap<String, Vec<ClientAttachmentDraft>>,
    /// The new conversation each project has open and not yet sent: a thread id made
    /// here, which the core does not have until the first message is accepted. Its draft,
    /// files and sending state are keyed by that id like any thread's, so the first
    /// message needs no move. Kept while this window lives; never written to disk.
    pub new_conversations: BTreeMap<ProjectId, ThreadId>,
    /// The new conversations whose first message the core accepted and whose thread it has not
    /// listed yet: its events follow the reply.
    pub(in crate::core_client) awaiting_threads: BTreeMap<String, ProjectId>,
    /// The bubbles of the composer's messages the core has not taken in: a browser tab's, or
    /// the desktop's (see [`web_shell::outbox::Outbox::desktop`]).
    pub web_outbox: web_shell::outbox::Outbox,
    pub sending: std::collections::BTreeSet<String>,
    pub loading_attachments: BTreeMap<String, usize>,
    /// Counts the attachment operations of each thread's composer (see `touch_attachments`).
    pub attachment_epochs: BTreeMap<String, u64>,
    pub outcome_unknown: std::collections::BTreeSet<String>,
    /// What the latest settled Continue or message of each thread came to in this window, by the
    /// order it was issued in: the number, and the core's refusal when it refused. Not saved, and
    /// not cleared by a session read. Only the desktop fills it (see `Pending::Command`).
    pub continue_outcomes: BTreeMap<String, (u64, Option<String>)>,
    /// The number the last such command was issued with.
    continue_issued: u64,
    /// The pressed operation buttons of conversations that the core has not settled. Kept across
    /// the selection and the connection. Only the desktop draws it.
    pub(crate) clicks: click_ops::Clicks,
    pub connected: bool,
    pub status: String,
    /// The reason the core refused a Stop, kept across the session read that follows it so the
    /// window still says it once that session replaces the status (see `begin_session`).
    pub refusal_notice: Option<String>,
    /// Why the core refused the last Stop (a changed target or a failed one), shown by the
    /// one-column Web, which has no footer to say it. Kept across a new session; cleared by Dismiss,
    /// by the next command and by a lost connection.
    pub stop_notice: Option<String>,
    /// The last connection/session failure, shown only on hover until recovery.
    pub status_detail: Option<String>,
    /// Why the page in a browser has to be reloaded, while it does (see [`ReloadNotice`]).
    pub reload_notice: Option<ReloadNotice>,
    pub changed: Arc<tokio::sync::Notify>,
    /// What the connected core offers; features are shown only for what it does.
    pub capabilities: Vec<Capability>,
    /// The per-area features, fed by the shared connection (`features/`).
    pub features: features::Features,
    /// Counts the projections [`Self::replace_projection`] installed, so what was
    /// asked of an earlier one (message bodies) is asked of the new one again.
    pub projection: u64,
    /// Changes with the selected project/thread, even if the user returns to
    /// the same conversation before the connection drains its queue.
    pub conversation_selection_epoch: u64,
    /// What the window says until the first projection is in (see `launch_progress`).
    pub launch: launch_progress::LaunchProgress,
    /// The branch being created from a completed turn, and why the last one was refused.
    pub branching: branches::Branching,
    /// When the session was decided to be read again on the connection that stands, while
    /// the cut it replaces is still on screen; `None` otherwise (also on first connect and
    /// after a real disconnect). Local to this window: the core never hears of it. While it
    /// is set nothing that changes state is sent from that cut (see [`Self::syncing`]).
    resync_started_at: Option<web_time::Instant>,
    /// Feature reads that reached the queue while the cut was being replaced: the connection
    /// keeps them instead of refusing them (it would not be a disconnection) and sends them,
    /// in order and once, right after the install; a real disconnection refuses them.
    held_queries: Vec<features::FeatureAction>,
    /// Each hold of the lock the actor ended with a publication, as the cursor it showed.
    #[cfg(test)]
    pub(crate) published: Vec<Option<workbench_protocol::events::EventCursor>>,
    /// What the features asked the queue for while the cut was being replaced, in the order they
    /// asked, whatever the queue then did with it: the feature, and the kind of request.
    #[cfg(test)]
    pub(crate) offered_while_syncing: Vec<(features::FeatureId, &'static str)>,
}

/// How long a re-read has to last before the window says so. Shorter ones refuse what a
/// person does on the old cut, but draw nothing.
pub(crate) const SYNC_VISIBLE_AFTER: std::time::Duration = std::time::Duration::from_millis(400);

/// What the person is told when something they did is not sent while the cut is replaced.
pub(crate) const NOT_SENT_SYNCING: &str = "Not sent.";

/// The band while the cut is replaced, and the tooltip of a control it turned off.
pub(crate) const SYNCING: &str = "Syncing…";

const SYNC_STATE: &str = "core-client-sync-state";

/// Whether the conversation holds its reads in this frame: the cut on screen is being
/// replaced. Set once per frame by the screen, so what draws a transcript, a run or a card
/// need not be handed it.
pub(crate) fn reads_held(ctx: &egui::Context) -> bool {
    sync_state(ctx).0
}

/// Whether the replacement is shown in this frame, so the controls that change state are
/// drawn off.
pub(crate) fn changes_off(ctx: &egui::Context) -> bool {
    sync_state(ctx).1
}

fn sync_state(ctx: &egui::Context) -> (bool, bool) {
    ctx.data(|data| data.get_temp::<(bool, bool)>(egui::Id::unique(SYNC_STATE)))
        .unwrap_or_default()
}

fn set_sync_state(ctx: &egui::Context, syncing: bool, shown: bool) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(SYNC_STATE), (syncing, shown)));
}

impl Shared {
    /// A window over a core without providers that is not about them (the end-to-end scenarios
    /// run on a fixed model): the first-run Providers screen would cover what they click.
    #[cfg(feature = "test-support")]
    pub fn skip_first_run_onboarding(&mut self) {
        if let Some(settings) = self.features.settings_mut() {
            settings.skip_onboarding();
        }
    }

    /// The number a Continue or message is issued with: later commands have larger ones.
    fn next_continue_issue(&mut self) -> u64 {
        self.continue_issued += 1;
        self.continue_issued
    }

    /// Records what the command issued as `issued` came to for `thread`: `refusal` is the core's
    /// reason, `None` when it accepted. A result that settles late does not replace one of a
    /// command issued after it.
    pub(crate) fn settle_continue(&mut self, thread: &str, issued: u64, refusal: Option<String>) {
        if self
            .continue_outcomes
            .get(thread)
            .is_some_and(|(latest, _)| *latest > issued)
        {
            return;
        }
        self.continue_outcomes
            .insert(thread.to_owned(), (issued, refusal));
    }

    /// The first message of the new conversation `thread` was refused for good. The new
    /// conversation's screen has no bubble to show it in, so its words go back to the composer (after
    /// what the person typed there since, as Restore to composer does), where they can be sent again.
    pub(crate) fn web_first_message_refused(&mut self, thread: &str, submission: Option<&str>) {
        let Some(text) = self.web_outbox.take_waiting(thread, submission) else {
            return;
        };
        let draft = self.drafts.entry(thread.to_owned()).or_default();
        if !draft.text.is_empty() {
            draft.text.push('\n');
        }
        draft.text.push_str(&text);
        draft.revision += 1;
        if let Ok(id) = ThreadId::new(thread) {
            web_shell::drafts::edited(&id, &draft.text);
        }
    }

    /// The message of `thread` that a browser tab put in a bubble was not put to the core at all:
    /// its words go back to the composer when it holds none, and stay as not sent when it does.
    pub(crate) fn web_unsent(&mut self, thread: &str, reason: &str) {
        let empty = self
            .drafts
            .get(thread)
            .is_none_or(|draft| draft.text.is_empty());
        if let Some(text) = self.web_outbox.unsent(thread, reason, empty) {
            let draft = self.drafts.entry(thread.to_owned()).or_default();
            draft.text = text;
            draft.revision += 1;
        }
    }

    /// The submission of `command` when it is a desktop message that waits in a bubble.
    fn desktop_bubble(&self, command: &workbench_protocol::commands::Command) -> Option<String> {
        web_message(command)
            .map(|(_, _, submission)| submission)
            .filter(|submission| self.web_outbox.has_desktop(submission))
    }

    /// Queues the send that was held for one pass (see `conversation::HeldSend`), unless what
    /// it was made against has changed meanwhile. Either way it now waits in a bubble.
    fn flush_held(&mut self, tx: &tokio::sync::mpsc::Sender<Action>, held: conversation::HeldSend) {
        let conversation::HeldSend {
            thread,
            text,
            submission,
            reattach,
            action,
            capture,
        } = held;
        let id = thread.to_string();
        self.web_outbox
            .begin_desktop(thread, text, submission.clone(), reattach);
        let changed_files = conversation::ready_files(&self.attachment_drafts, &id)
            != capture.files
            || self
                .loading_attachments
                .get(&id)
                .is_some_and(|count| *count > 0);
        let refusal = if capture.syncing
            || self.syncing()
            || self.projection != capture.projection
            || self.cache.cursor().map(|cursor| cursor.core_epoch) != capture.epoch
        {
            Some((connection::HELD_REREAD, NOT_SENT_SYNCING.to_owned()))
        } else if !self.connected {
            Some((
                connection::HELD_DISCONNECTED,
                connection::NOT_SENT.to_owned(),
            ))
        } else {
            let changed = if changed_files {
                Some(connection::HELD_FILES_CHANGED)
            } else if self
                .drafts
                .get(&id)
                .is_none_or(|draft| draft.revision != capture.revision)
            {
                Some(connection::HELD_MESSAGE_CHANGED)
            } else {
                None
            };
            changed.map(|reason| (reason, format!("Not sent: {reason}")))
        };
        match refusal {
            Some((reason, status)) => {
                self.web_outbox.desktop_refused(&submission, reason);
                self.status = status;
            }
            None => {
                enqueue(tx, self, action);
            }
        }
    }

    pub fn take_attachment_drafts(&mut self, thread: &str) -> Option<Vec<ClientAttachmentDraft>> {
        if !self.can_discard_attachments(thread) {
            return None;
        }
        self.drop_attachment_drafts(thread)
    }

    /// Takes every pending file of `thread`, as an accepted message does.
    pub fn drop_attachment_drafts(&mut self, thread: &str) -> Option<Vec<ClientAttachmentDraft>> {
        self.touch_attachments(thread);
        self.attachment_drafts.remove(thread)
    }

    /// An attachment operation of `thread` (a file added, removed, read or taken by a send):
    /// an Edit or Restore that began before it no longer finds its composer as it was, even
    /// when the files look the same again.
    pub fn touch_attachments(&mut self, thread: &str) {
        *self.attachment_epochs.entry(thread.to_owned()).or_default() += 1;
    }
    pub fn can_discard_attachments(&self, thread: &str) -> bool {
        can_discard_attachments(
            &self.sending,
            &self.loading_attachments,
            &self.attachment_drafts,
            thread,
        )
    }

    pub fn can_send(&self, thread: &str) -> bool {
        can_send(
            &self.sending,
            &self.loading_attachments,
            &self.attachment_drafts,
            thread,
        )
    }

    /// A control-session transition, not a render-time observation. Call once so
    /// a collapsed/minimized feature cannot retain core-derived bodies or textures.
    fn disconnect(&mut self) {
        self.refusal_notice = None;
        self.stop_notice = None;
        for action in std::mem::take(&mut self.held_queries) {
            self.features.refuse(&action, "disconnected");
        }
        self.resync_started_at = None;
        self.cache.composing.clear();
        self.cache.card_snapshots.clear();
        self.cache.discord_cards.clear();
        if self.connected {
            self.connected = false;
            self.features.disconnected();
        }
    }

    fn attachment_draft(
        &mut self,
        project: ProjectId,
        thread: &str,
        file: AttachmentFile,
    ) -> &mut ClientAttachmentDraft {
        let known = self
            .attachment_drafts
            .get(thread)
            .is_some_and(|drafts| drafts.iter().any(|draft| draft.id == file.draft_id));
        if !known {
            self.touch_attachments(thread);
        }
        let drafts = self.attachment_drafts.entry(thread.to_owned()).or_default();
        let position = drafts
            .iter()
            .position(|draft| draft.id == file.draft_id)
            .unwrap_or_else(|| {
                drafts.push(ClientAttachmentDraft::new(project, file));
                drafts.len() - 1
            });
        &mut drafts[position]
    }

    /// A snapshot cut arrived (connect, reconnect or resync): replace the
    /// projection, then restart the features on it. Features see their reset
    /// first, then the events that arrived during the cut, then the `held`
    /// replies (resolved outcomes of commands whose reply was lost), so a reset
    /// never discards a resolved reply.
    pub fn begin_session(
        &mut self,
        cache: cache::Cache,
        capabilities: Vec<Capability>,
        delivered: &[workbench_protocol::events::UiEvent],
        held: Vec<features::HeldReply>,
    ) {
        self.replace_projection(cache);
        self.capabilities = capabilities;
        self.features.begin_session(delivered, held);
        self.connected = true;
        self.resync_started_at = None;
        self.status = self
            .refusal_notice
            .take()
            .unwrap_or_else(|| CONNECTED.into());
        self.status_detail = None;
    }

    /// Context-only events still update the cache and redraw the UI, but do not
    /// invalidate the execution feature's structural reads.
    #[cfg(test)]
    fn deliver_event(&mut self, event: workbench_protocol::events::EventEnvelope) -> bool {
        self.deliver_event_with(event, None)
    }

    /// [`Self::deliver_event`], finding committed rows through `rows` (see
    /// [`cache::RowPositions`]) when the events of one run are applied together.
    fn deliver_event_with(
        &mut self,
        event: workbench_protocol::events::EventEnvelope,
        rows: Option<&mut cache::RowPositions>,
    ) -> bool {
        let changed = click_ops::Target::changed_by(&event.event);
        let mut delivered = false;
        let applied = self.cache.event_delivering_with(
            event,
            |event, context_only| {
                if !context_only {
                    self.features.event(event);
                    delivered = true;
                }
            },
            rows,
        );
        // Once per event, not once per frame: a later one may undo what this one showed.
        if delivered {
            self.clicks.witness(&changed, &self.cache);
        }
        applied
    }

    /// The cut on screen is to be replaced by a new read on the connection that stands.
    /// From now until the new one is installed, what the person does on the old cut is
    /// refused. A cut not yet shown (first connect, after a disconnect) has nothing to
    /// refuse and keeps its own handling.
    fn begin_resync(&mut self, now: web_time::Instant) {
        if self.connected {
            self.resync_started_at.get_or_insert(now);
        }
    }

    /// Whether the cut on screen is being replaced: nothing that changes state is sent.
    pub fn syncing(&self) -> bool {
        self.resync_started_at.is_some()
    }

    /// How long the window waits before it shows the replacement (`None` when there is none
    /// or it is already shown), for the repaint that has to come then.
    pub fn sync_wait(&self, now: web_time::Instant) -> Option<std::time::Duration> {
        let started = self.resync_started_at?;
        SYNC_VISIBLE_AFTER
            .checked_sub(now.saturating_duration_since(started))
            .filter(|left| !left.is_zero())
    }

    /// Whether the replacement has lasted long enough to be drawn: dimmed, with the band
    /// and the controls that change state disabled. A short one is refused but not shown.
    pub fn sync_visible(&self, now: web_time::Instant) -> bool {
        self.syncing() && self.sync_wait(now).is_none()
    }

    #[cfg(test)]
    pub(crate) fn begin_resync_at(&mut self, at: web_time::Instant) {
        self.connected = true;
        self.resync_started_at = Some(at);
    }

    fn transcript_cut(&self, thread: &ThreadId) -> TranscriptCut {
        use transcript::HistoryArrival;
        let Some(previous) = &self.previous_transcript else {
            return TranscriptCut::Live;
        };
        match transcript::history_arrival(&self.cache, thread) {
            HistoryArrival::Settled => TranscriptCut::Live,
            HistoryArrival::Reading(pull) if transcript::has_thread_rows(previous, thread) => {
                TranscriptCut::Held(pull)
            }
            HistoryArrival::Reading(_) => TranscriptCut::LiveWhileReading,
        }
    }

    /// Keeps the answer of a context read for `group`, unless it was asked in a projection that
    /// has since been replaced, or a later read of the group has answered.
    fn question_context_answered(
        &mut self,
        projection: u64,
        group: &workbench_protocol::ids::QuestionGroupId,
        found: cache::QuestionContext,
    ) {
        let held = self.cache.question_contexts.get(group.as_str());
        if self.projection == projection
            && held.is_none_or(|held| held.request() <= found.request())
        {
            self.cache
                .question_contexts
                .insert(group.to_string(), found);
        }
    }

    /// Replace a disposable cut without discarding human input or uncertainty.
    pub fn replace_projection(&mut self, cache: cache::Cache) {
        if self.cache.cursor().is_some()
            && self.cache.cursor().map(|c| c.core_epoch) != cache.cursor().map(|c| c.core_epoch)
        {
            for image in self.attachment_drafts.values_mut().flatten() {
                if !image.uncertain {
                    image.reference = None;
                    image.upload_id = None;
                    image.next_offset = 0;
                    image.uploading = false;
                }
            }
        }
        // Keep the existing held cut while the selected thread has nothing to
        // draw yet: a held cut, or an intermediate cut that has no rows of the
        // selected thread either (so a thread visited meanwhile can still
        // return to the older cut's rows).
        let keep_held_cut =
            self.selected_thread
                .as_ref()
                .is_some_and(|thread| match self.transcript_cut(thread) {
                    TranscriptCut::Held(_) => true,
                    TranscriptCut::LiveWhileReading => {
                        !transcript::has_thread_rows(&self.cache, thread)
                    }
                    TranscriptCut::Live => false,
                });
        let previous = std::mem::replace(&mut self.cache, cache);
        previous.card_snapshots.clear();
        if !keep_held_cut {
            self.previous_transcript = self.selected_thread.is_some().then_some(previous);
        }
        self.projection += 1;
        // A cut read after the reply lists the thread.
        self.awaiting_threads.clear();
    }

    /// A Web action left the queue. Wake the view only if a body read was deferred.
    #[cfg(any(target_arch = "wasm32", test))]
    fn web_action_dequeued(shared: &Mutex<Self>, ctx: &egui::Context) {
        let deferred = std::mem::take(
            &mut shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cache
                .web_body_reads_deferred,
        );
        if deferred {
            ctx.request_repaint();
        }
    }
}

fn can_discard_attachments(
    sending: &std::collections::BTreeSet<String>,
    loading: &BTreeMap<String, usize>,
    drafts: &BTreeMap<String, Vec<ClientAttachmentDraft>>,
    thread: &str,
) -> bool {
    !sending.contains(thread)
        && loading.get(thread).copied().unwrap_or(0) == 0
        && !drafts
            .get(thread)
            .into_iter()
            .flatten()
            .any(|i| i.uploading)
}

fn can_send(
    sending: &std::collections::BTreeSet<String>,
    loading: &BTreeMap<String, usize>,
    drafts: &BTreeMap<String, Vec<ClientAttachmentDraft>>,
    thread: &str,
) -> bool {
    !sending.contains(thread)
        && loading.get(thread).copied().unwrap_or(0) == 0
        && !drafts
            .get(thread)
            .into_iter()
            .flatten()
            .any(|i| i.reference.is_none() || i.uploading)
}

pub(crate) const CONNECTED: &str = "Connected";
pub(crate) const QUEUE_FULL: &str =
    "The client's send queue is full or disconnected. Your input is kept.";

pub fn client_config() -> ClientConfig {
    let mut config = ClientConfig::new(
        ClientId::new(format!("desktop-{}", uuid::Uuid::new_v4())).expect("uuid fits"),
        BuildInfo {
            name: "evorch-gui".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            revision: None,
        },
    );
    config.local_surface = Some(LocalSurface::Desktop);
    config.required_capabilities = vec![
        Capability::Commands,
        Capability::Queries,
        Capability::Conversation,
        Capability::SnapshotEvents,
        Capability::InputReceipts,
        Capability::Questions,
        Capability::Approvals,
        Capability::CommittedBodies,
    ];
    config
}

#[cfg(not(target_arch = "wasm32"))]
pub fn run(config_dir: PathBuf, title: String) -> Result<(), String> {
    run_after_update(config_dir, title, None)
}

/// [`run`] for a window that an update started: `handoff` is the descriptor to report on and
/// the pid of the core it expects (see `update::handoff`).
#[cfg(not(target_arch = "wasm32"))]
pub fn run_after_update(
    config_dir: PathBuf,
    title: String,
    handoff: Option<(i32, u32)>,
) -> Result<(), String> {
    let handoff = handoff
        .map(|(fd, pid)| update::handoff::Expect::from_fd(fd, pid))
        .transpose()
        .map_err(|e| format!("update handoff: {e}"))?;
    let identity = core_instance::ConfigIdentity::new(&config_dir)
        .map_err(|e| format!("configuration directory {}: {e}", config_dir.display()))?;
    // The launcher starts only the evorch-core installed beside this executable. Without
    // one there is nothing to connect to or start, and no other runtime takes its place.
    let binary = core_launcher::CoreBinary::sibling().map_err(|e| {
        format!(
            "evorch-core is not available beside evorch-gui ({e}); \
             evorch-gui does not run its own runtime in its place"
        )
    })?;
    let launcher = core_launcher::Launcher::new(identity, binary, client_config())
        .map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let options = crate::window::native_options(&title);
    let settings = ui_settings(&config_dir);
    let ui_settings_path = config_dir.join("ui.toml");
    let theme_preset = settings.theme_preset;
    let keybinds = crate::ui_settings::configured_panel_keybinds(&settings.keybinds, &config_dir);
    eframe::run_native(
        &title,
        options,
        Box::new(move |cc| {
            crate::theme::style::install_preset(&cc.egui_ctx, theme_preset);
            let shared = Arc::new(Mutex::new(Shared {
                launch: launch_progress::LaunchProgress::starting(),
                ..Shared::default()
            }));
            let reporting = handoff.is_some();
            shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .update
                .handoff = handoff;
            if let Some(browser) = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .features
                .browser_mut()
            {
                let ctx = cc.egui_ctx.clone();
                browser.configure_preview(
                    config_dir.clone(),
                    std::sync::Arc::new(move || ctx.request_repaint()),
                );
            }
            shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .update
                .notice = update::notice_view::NoticeState::load(&config_dir);
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            if reporting {
                runtime.spawn(update::handoff::drive(shared.clone()));
            }
            let task = runtime.spawn(connection::serve(
                launcher,
                rx,
                shared.clone(),
                cc.egui_ctx.clone(),
            ));
            let local = local::LocalPanes::new(
                Arc::new(crate::diff::GitCliDiffSource),
                Some(Arc::new(crate::pty::ShellSpawner::from_env())),
            );
            Ok(Box::new(CoreClientApp {
                screen: CoreClientScreen::new(shared, tx, None, None)
                    .with_local_panes(local)
                    .with_keymap(core_keymap(&keybinds))
                    .with_ui_settings(ui_settings_path, theme_preset)
                    .with_state_store(persistence::ClientStateStore::in_config_dir(&config_dir)),
                _runtime: runtime,
                task,
            }))
        }),
    )
    .map_err(|e| e.to_string())
}

/// The workbench's UI settings (theme and keymap), shared with the embedded one: a file
/// that does not load gives the defaults, as in the embedded workbench.
#[cfg(not(target_arch = "wasm32"))]
fn ui_settings(config_dir: &std::path::Path) -> crate::ui_settings::UiSettings {
    let path = config_dir.join("ui.toml");
    if !path.exists() {
        return crate::ui_settings::UiSettings::default();
    }
    crate::ui_settings::load_settings(&path).unwrap_or_else(|error| {
        tracing::warn!(%error, "UI settings load failed; using Graphite defaults");
        crate::ui_settings::UiSettings::default()
    })
}

/// The embedded workbench's keymap without the composer role switch, which the core
/// client has no use for: a chord bound to it is left to the terminal and the widgets.
/// `settings` are those of `ui.toml` with `config.toml`'s `[panel.keybinds]` over them,
/// as the embedded workbench merges them.
fn core_keymap(settings: &crate::ui_settings::KeybindSettings) -> crate::keymap::Keymap {
    let mut settings = settings.clone();
    settings
        .bindings
        .remove(&crate::ui_settings::KeyAction::CycleAgentRole);
    crate::keymap::Keymap::from_settings(&settings)
}

#[cfg(not(target_arch = "wasm32"))]
pub struct CoreClientApp {
    screen: CoreClientScreen,
    _runtime: tokio::runtime::Runtime,
    task: tokio::task::JoinHandle<()>,
}

/// How many run tabs ask for their history in one frame.
const RUN_READS_PER_FRAME: usize = 8;

/// What the window draws, apart from the runtime that serves the connection: the features, the
/// selector and the conversation controls, over the shared projection. It is the whole page,
/// so a test can draw exactly what the window draws.
pub struct CoreClientScreen {
    shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Sender<Action>,
    selected: Option<ThreadId>,
    project: Option<ProjectId>,
    conversation: conversation::ConversationPane,
    dock: egui_dock::DockState<shell::CoreTab>,
    /// The outer columns folded to a rail, kept out of `dock`.
    side: side_panes::SidePanes,
    /// The question asked when the window is closed.
    close: close_confirm::CloseConfirm,
    notifications: notifications::NotificationLog,
    run_tabs: run_tabs::RunTabs,
    subagents: subagent_panes::SubagentPanes,
    attention: attention::TabAttention,
    local: local::LocalPanes,
    keymap: crate::keymap::Keymap,
    store: Option<persistence::ClientStateStore>,
    window_rects: persistence::WindowRects,
    folded_view: Option<shell::FoldedView>,
    /// The file's state, applied when the first frame is drawn.
    restore: Option<persistence::SavedState>,
    /// The file's selection, applied once the first snapshot is in.
    pending_selection: Option<persistence::SavedSelection>,
    /// Whether the restored run tabs still wait for the first snapshot, which drops
    /// those of threads the core no longer has.
    pending_run_tab_prune: bool,
    theme: theme::ThemePicker,
    thread_search: thread_search::ThreadSearch,
    /// The Web's shell; `None` on the desktop, whose window is drawn as it always was.
    web: Option<web_shell::WebShell>,
    /// The moment a frame is drawn at, for a test that sets it.
    #[cfg(test)]
    clock_at: Option<web_time::Instant>,
}

impl CoreClientScreen {
    /// The moment this frame is judged at (the replacement of a cut is shown after a while).
    fn clock(&self) -> web_time::Instant {
        #[cfg(test)]
        if let Some(at) = self.clock_at {
            return at;
        }
        web_time::Instant::now()
    }

    pub fn new(
        shared: Arc<Mutex<Shared>>,
        actions: tokio::sync::mpsc::Sender<Action>,
        project: Option<ProjectId>,
        selected: Option<ThreadId>,
    ) -> Self {
        {
            let mut shared = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            shared.selected_thread.clone_from(&selected);
            shared
                .features
                .follow_selection(project.as_ref(), selected.as_ref());
            shared.web_outbox.set_desktop(true);
        }
        Self {
            shared,
            actions,
            selected,
            project,
            conversation: conversation::ConversationPane::default(),
            dock: shell::default_dock(),
            side: side_panes::SidePanes::default(),
            close: close_confirm::CloseConfirm::default(),
            notifications: notifications::NotificationLog::default(),
            run_tabs: run_tabs::RunTabs::default(),
            subagents: subagent_panes::SubagentPanes::default(),
            attention: attention::TabAttention::default(),
            local: local::LocalPanes::default(),
            keymap: core_keymap(&crate::ui_settings::KeybindSettings::default()),
            store: None,
            window_rects: persistence::WindowRects::default(),
            folded_view: None,
            restore: None,
            pending_selection: None,
            pending_run_tab_prune: false,
            theme: theme::ThemePicker::default(),
            thread_search: thread_search::ThreadSearch::default(),
            web: None,
            #[cfg(test)]
            clock_at: None,
        }
    }

    /// The `ui.toml` the theme picker saves to, and the preset the window started with.
    #[must_use]
    pub fn with_ui_settings(
        mut self,
        path: PathBuf,
        preset: crate::theme::style::ThemePreset,
    ) -> Self {
        self.theme = theme::ThemePicker::new(Some(path), preset);
        self
    }

    /// Where the dock drew the leaf with `tab` in front in the last frame, its tab bar
    /// included. For the crops of the README screenshots.
    pub fn pane_rect(&self, tab: shell::CoreTab) -> Option<egui::Rect> {
        self.dock
            .iter_leaves()
            .find(|(_, leaf)| leaf.tabs.get(leaf.active.0) == Some(&tab))
            .map(|(_, leaf)| leaf.rect)
    }

    /// The chords from the UI settings; without this, the default ones.
    #[must_use]
    pub fn with_keymap(mut self, keymap: crate::keymap::Keymap) -> Self {
        self.keymap = keymap;
        self
    }

    /// Draws the window as the Web's: the dock of the panes the Web offers over a footer, or,
    /// in a narrow window, one column. The desktop never calls this.
    #[must_use]
    pub fn with_web_shell(mut self, web: web_shell::WebShell) -> Self {
        self.dock = shell::web_default_dock();
        self.web = Some(web);
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .web_outbox
            .set_desktop(false);
        self
    }

    /// The Web's appearance: `preset` is the one the browser kept, and a choice goes to `save`
    /// (the browser's storage) instead of the desktop's `ui.toml`.
    #[must_use]
    pub fn with_web_theme(
        mut self,
        preset: crate::theme::style::ThemePreset,
        save: web_shell::theme_store::SavePreset,
    ) -> Self {
        self.theme = theme::ThemePicker::for_web(preset, save);
        self
    }

    /// The Web shell's state, for the page that holds the address bar.
    pub fn web_shell_mut(&mut self) -> Option<&mut web_shell::WebShell> {
        self.web.as_mut()
    }

    /// The session file the layout and the selection are restored from and saved to;
    /// without one nothing is read or written.
    #[must_use]
    pub fn with_state_store(mut self, store: persistence::ClientStateStore) -> Self {
        self.restore = store.load();
        self.store = Some(store);
        self
    }

    /// Saves the layout, the run tabs and the selection to the session file, if any, as
    /// the window closes. A file this build could not read is left as it is.
    pub fn save_state(&self) {
        let shared = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.save_with(&shared, false);
    }

    /// `explicit` for the save chord, which also replaces a file this build could not read.
    fn save_with(&self, shared: &Shared, explicit: bool) {
        // Before the first frame the file was not applied, and stays as it is.
        let Some(store) = self.store.as_ref().filter(|_| self.restore.is_none()) else {
            return;
        };
        let (collapsed_projects, hidden_projects) = shared
            .features
            .workspace()
            .map(|workspace| workspace.project_visibility())
            .map(|(collapsed, hidden)| (collapsed.clone(), hidden.clone()))
            .unwrap_or_default();
        let state = persistence::SavedState {
            layout: persistence::extract(&self.dock, &self.local.files, &self.window_rects).map(
                |layout| persistence::Layout {
                    collapsed: persistence::extract_collapsed(&self.side, &self.local.files),
                    ..layout
                },
            ),
            run_tabs: self.run_tabs.panes(),
            selection: self.saved_selection(shared),
            folded_threads: shared
                .features
                .workspace()
                .map(|workspace| workspace.folded_threads())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|thread| workbench_protocol::ids::ThreadId::new(thread).ok())
                .collect(),
            closed_lanes: shared
                .features
                .workspace()
                .map(|workspace| workspace.closed_lanes())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|thread| workbench_protocol::ids::ThreadId::new(thread).ok())
                .collect(),
            collapsed_projects,
            hidden_projects,
            collapsed_categories: shared
                .features
                .workspace()
                .map(|workspace| workspace.collapsed_categories().into_iter().collect())
                .unwrap_or_default(),
        };
        let saved = if explicit {
            store.save(&state).map(|()| true)
        } else {
            store.autosave(&state)
        };
        match saved {
            Ok(true) => {}
            Ok(false) => tracing::info!(
                path = %store.path().display(),
                "kept the layout file this build could not read; save the layout to replace it"
            ),
            Err(error) => {
                tracing::warn!(path = %store.path().display(), %error, "failed to save layout");
            }
        }
    }

    /// The restored selection until it is applied; then the selected project, with its
    /// thread only when the core has it (a new conversation is not kept).
    fn saved_selection(&self, shared: &Shared) -> Option<persistence::SavedSelection> {
        if let Some(pending) = &self.pending_selection {
            return Some(pending.clone());
        }
        let project = self.project.clone()?;
        if project.as_str() == workbench_protocol::conversation::SETUP_PROJECT_ID {
            return shared.last_ordinary_selection.clone();
        }
        let thread = self.selected.clone().filter(|thread| {
            shared
                .cache
                .threads
                .get(thread.as_str())
                .is_some_and(|summary| summary.project == project)
        });
        Some(persistence::SavedSelection { project, thread })
    }

    /// Names what the tabs and the panes of the Subagents tab show: the model the core
    /// reported for each, and what each lacks is asked of it on its own terms, whatever the
    /// Subagents list shows.
    fn follow_subagents(
        subagents: &subagent_panes::SubagentPanes,
        run_tabs: &mut run_tabs::RunTabs,
        shared: &mut Shared,
    ) {
        let Some(execution) = shared.features.execution_mut() else {
            return;
        };
        let shown: Vec<_> = run_tabs
            .shown_tabs()
            .map(|(id, tab)| (id, tab.run.clone()))
            .collect();
        for (id, run) in shown {
            if let Some(model) = execution.run_model(&run) {
                run_tabs.set_model(id, model);
            }
        }
        // A name once, a model once and once more when the run works.
        let wanted: Vec<_> = run_tabs
            .shown_tabs()
            .filter(|(_, tab)| tab.name.is_none() || tab.model.is_none())
            .map(|(id, tab)| {
                (
                    id,
                    tab.thread.clone(),
                    tab.run.clone(),
                    (tab.name.is_none(), tab.model.is_none()),
                )
            })
            .collect();
        let live = |cache: &cache::Cache, run: &RunId| {
            cache.runs.get(run.as_str()).is_some_and(|summary| {
                matches!(
                    summary.phase,
                    RunPhase::Pending
                        | RunPhase::Running
                        | RunPhase::WaitingForUser
                        | RunPhase::WaitingForApproval
                )
            })
        };
        for (id, thread, run, (unnamed, modelless)) in wanted {
            if unnamed {
                match execution.run_name(&run) {
                    Some(name) => run_tabs.set_name(id, name),
                    None => execution.want_name(thread.clone(), run.clone()),
                }
            }
            if modelless {
                let live = live(&shared.cache, &run);
                execution.want_model(thread, run, live);
            }
        }
        // The runs the Agents tab stacks or has open, and those it lists of its lanes' threads,
        // not each finished one of this thread it offers. Only the open run's heading names a
        // model: a stacked pane's does not.
        // Staged anew every frame and asked for by the pass that draws the tab: a hidden tab, a
        // minimized window or a run that left its scope asks for nothing.
        let model = subagents
            .open_owned()
            .filter(|(_, run)| execution.run_model(run).is_none())
            .map(|(thread, run)| (thread.clone(), run.clone(), live(&shared.cache, run)));
        let names: Vec<_> = subagents
            .shown_runs()
            .filter(|(_, run)| execution.run_name(run).is_none())
            .map(|(thread, run)| (thread.clone(), run.clone()))
            .collect();
        execution.set_agent_wants(names, model);
    }

    fn apply_restore(&mut self, state: persistence::SavedState) {
        if let Some(workspace) = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .features
            .workspace_mut()
        {
            workspace.restore_folded_threads(
                state
                    .folded_threads
                    .iter()
                    .map(|thread| thread.as_str().to_owned()),
            );
            workspace.restore_closed_lanes(
                state
                    .closed_lanes
                    .iter()
                    .map(|thread| thread.as_str().to_owned()),
            );
            workspace.restore_project_visibility(state.collapsed_projects, state.hidden_projects);
            workspace.restore_collapsed_categories(state.collapsed_categories);
        }
        self.dock = persistence::restore_dock(state.layout.as_ref(), &mut self.local.files);
        self.side = persistence::restore_side_panes(state.layout.as_ref(), &mut self.local.files);
        if self.web.is_some() {
            if state.layout.is_none() {
                self.dock = shell::web_default_dock();
            }
            keep_web_panes_only(&mut self.dock, &mut self.side);
        }
        shell::place_decisions(&mut self.dock, &mut self.side);
        self.window_rects = persistence::WindowRects::default();
        self.pending_run_tab_prune = !state.run_tabs.is_empty();
        self.run_tabs.restore_hidden(state.run_tabs);
        self.pending_selection = state.selection;
    }

    /// The hash the address bar is to show after the person went somewhere, once.
    pub fn take_web_hash(&mut self) -> Option<String> {
        self.web.as_mut().and_then(web_shell::WebShell::take_hash)
    }

    /// The Diff's source and the Terminal's shell; without this the Diff reads git and
    /// the Terminal starts no shell.
    #[must_use]
    pub fn with_local_panes(mut self, local: local::LocalPanes) -> Self {
        self.local = local;
        self
    }

    /// [`Shared::skip_first_run_onboarding`] for the state this window shows.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn without_first_run_onboarding(self) -> Self {
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .skip_first_run_onboarding();
        self
    }

    /// Before egui reads the input of a frame: a focused terminal takes the keys, a
    /// focused composer Tab and the pasted or dropped files.
    pub fn raw_input_hook(&mut self, raw_input: &mut egui::RawInput) {
        let keymap = &self.keymap;
        self.local.capture_input(raw_input, |key, modifiers| {
            keymap.passes_through_terminal(key, modifiers)
        });
        if !self.local.terminal_focused() {
            let (project, thread) = (self.project.as_ref(), self.selected.as_ref());
            self.conversation.capture_input(raw_input, project, thread);
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let results = self.conversation.attachment_io.poll().collect::<Vec<_>>();
        for result in results {
            let Some((project, thread)) = self
                .conversation
                .attachment_imports
                .remove(&result.request_id)
            else {
                continue;
            };
            let mut shared = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(count) = shared.loading_attachments.get_mut(thread.as_str()) {
                *count = count.saturating_sub(1);
                shared.touch_attachments(thread.as_str());
            }
            match result.files {
                Ok(files) => {
                    for file in files {
                        enqueue(
                            &self.actions,
                            &mut shared,
                            Action::Upload {
                                project: project.clone(),
                                thread: thread.clone(),
                                file,
                            },
                        );
                    }
                }
                Err(error) => shared.status = error,
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut shared = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            say_external_notices(&mut shared, ui.ctx());
        }
        self.draw(ui);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for CoreClientApp {
    fn drop(&mut self) {
        // First: nothing more is started for an update, and a core it started that has not
        // answered is ended, whatever the actor and the update task are doing.
        let slot = self
            .screen
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update
            .slot
            .clone();
        slot.close();
        let actions = self.screen.actions.clone();
        let preview = self
            .screen
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .features
            .browser_mut()
            .and_then(|browser| browser.shutdown_preview());
        // Give the actor a bounded best-effort chance to discard known unused
        // attachments. This is resource cleanup, never an agent stop command.
        self._runtime.block_on(async {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), async {
                let _ = actions.send(Action::Shutdown).await;
                let _ = (&mut self.task).await;
            })
            .await;
        });
        self.task.abort();
        if let Some(worker) = preview {
            // The helper's orderly stop and profile removal, bounded: process-guard owns the
            // final cleanup if this window dies first.
            for _ in 0..40 {
                if worker.is_finished() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// A page or an image opened in the View pane, from a card or from the Artifacts pane. The
/// words of why not when the core offers no View.
fn open_in_view(shared: &mut Shared, open: transcript::artifacts::OpenArtifact) {
    if shared.features.is_shown(
        features::FeatureId::Browser,
        shared.connected,
        &shared.capabilities,
    ) {
        shared.features.open_in_view(open);
    } else {
        shared.status = "This core does not offer previews, so it cannot be opened in View".into();
    }
}

/// Hands a page or an image to the default app (the build of a browser tab has none: nothing
/// happens).
fn open_in_default_app(
    shared: &mut Shared,
    open: transcript::artifacts::OpenArtifact,
    window: &egui::Context,
) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let (connected, capabilities) = (shared.connected, shared.capabilities.clone());
        if let Err(why) = shared
            .features
            .request_external(open, window, connected, &capabilities)
        {
            shared.status = why;
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = (shared, open, window);
}

/// Says in the status line what became of the artifacts asked for in the default app: one note a
/// pass, so each is seen, and another pass is asked for while more wait.
#[cfg(not(target_arch = "wasm32"))]
fn say_external_notices(shared: &mut Shared, window: &egui::Context) {
    if let Some((note, more)) = shared.features.take_external_notice() {
        shared.status = note;
        if more {
            window.request_repaint();
        }
    }
}

/// Takes the panes the Web does not offer out of the dock and the folded columns, so that no
/// saved layout, and nothing a pane opens, leaves one there. A layout left without the
/// conversation is the Web's default one.
fn keep_web_panes_only(
    dock: &mut egui_dock::DockState<shell::CoreTab>,
    side: &mut side_panes::SidePanes,
) {
    web_shell::allow::retain_allowed(dock);
    for column in side.docks_mut() {
        web_shell::allow::retain_allowed(column);
    }
    if side
        .docks()
        .any(|column| column.iter_all_tabs().next().is_none())
    {
        *side = side_panes::SidePanes::default();
    }
    let holds = |dock: &egui_dock::DockState<shell::CoreTab>| {
        dock.find_tab(&shell::CoreTab::Conversation).is_some()
    };
    if !holds(dock) && !side.docks().any(holds) {
        *dock = shell::web_default_dock();
        *side = side_panes::SidePanes::default();
    }
}

/// Makes the selection and the dock follow the screen the address names, once per change of
/// the address; then, in the dock layout, makes the address follow the selection. A conversation
/// the core has not listed yet is waited for while the core is not connected.
#[allow(clippy::too_many_arguments)] // each one is a part of the screen the address moves
fn follow_web_route(
    web: &mut web_shell::WebShell,
    layout: Option<web_shell::Layout>,
    tx: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut Shared,
    project: &mut Option<ProjectId>,
    selected: &mut Option<ThreadId>,
    dock: &mut egui_dock::DockState<shell::CoreTab>,
    side: &mut side_panes::SidePanes,
) {
    use web_shell::Route;
    if web.unapplied() {
        let route = web.route().clone();
        let mut settled = true;
        match &route {
            // The project's own screen shows no conversation: coming back to it (the back button)
            // leaves the one that was open.
            Route::Threads(id) if project.as_ref() != Some(id) || selected.is_some() => {
                apply_navigation(
                    tx,
                    shared,
                    project,
                    selected,
                    Navigation::SelectProject(id.clone()),
                );
            }
            Route::Conversation(thread)
            | Route::Pane {
                thread: Some(thread),
                ..
            } if selected.as_ref() != Some(thread) => {
                if let Some(summary) = shared.cache.threads.get(thread.as_str()) {
                    let navigation = Navigation::SelectThread {
                        project: summary.project.clone(),
                        thread: thread.clone(),
                    };
                    apply_navigation(tx, shared, project, selected, navigation);
                } else if let Some(id) = shared.awaiting_threads.get(thread.as_str()) {
                    let navigation = Navigation::SelectThread {
                        project: id.clone(),
                        thread: thread.clone(),
                    };
                    apply_navigation(tx, shared, project, selected, navigation);
                } else if let Some(id) = shared
                    .new_conversations
                    .iter()
                    .find_map(|(id, new)| (new == thread).then(|| id.clone()))
                {
                    apply_navigation(
                        tx,
                        shared,
                        project,
                        selected,
                        Navigation::NewConversation(id),
                    );
                } else if let Some(id) = web_shell::drafts::new_conversation_project(thread)
                    .filter(|id| shared.cache.projects.contains_key(id.as_str()))
                {
                    // An unsent new conversation of an earlier page: the address names the id its
                    // draft was kept under.
                    shared.new_conversations.insert(id.clone(), thread.clone());
                    apply_navigation(
                        tx,
                        shared,
                        project,
                        selected,
                        Navigation::NewConversation(id),
                    );
                } else {
                    // Not listed (yet): wait for the first projection before giving up.
                    settled = shared.connected && !shared.syncing();
                }
            }
            _ => {}
        }
        if layout == Some(web_shell::Layout::Dock)
            && let Some(tab) = match &route {
                Route::Conversation(_) => Some(shell::CoreTab::Conversation),
                Route::Pane { tab, .. } => Some(*tab),
                Route::Decisions => Some(shell::CoreTab::Decisions),
                _ => None,
            }
        {
            // A tab of a folded column is unfolded, so that it is not opened a second time.
            side.reveal(dock, tab);
            shell::focus(dock, tab);
        }
        if settled {
            web.mark_applied();
            // What the address named is now what is shown: it is not the person's move.
            web.note_selection((project.clone(), selected.clone()));
        }
    }
    // The address follows the person's own moves only; an address that was just applied is not
    // written over by the selection it left in place.
    if layout == Some(web_shell::Layout::Dock)
        && !web.unapplied()
        && web.selection_moved((project.clone(), selected.clone()))
    {
        let route = web.dock_route(project.as_ref(), selected.as_ref());
        web.set_derived(route);
    }
}

/// Apply what the features asked for in a frame: send their requests and make
/// the selection changes they named, as a click on the built-in selector would.
///
/// Returns whether a new conversation was opened, which the screen shows and focuses.
fn apply_frame(
    tx: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut Shared,
    project: &mut Option<ProjectId>,
    selected: &mut Option<ThreadId>,
    frame: FeatureFrame,
) -> bool {
    for action in frame.data {
        enqueue(tx, shared, Action::Data(action));
    }
    for action in frame.html {
        enqueue(tx, shared, Action::Html(action));
    }
    for target in frame.observations {
        shared.features.observe_run(target);
    }
    for artifact in frame.previews {
        if shared.features.is_shown(
            features::FeatureId::Browser,
            shared.connected,
            &shared.capabilities,
        ) {
            shared.features.open_preview(artifact);
        } else {
            shared.status =
                "This core does not offer previews, so the preview cannot be opened".into();
        }
    }
    for open in frame.images {
        open_in_view(shared, open);
    }
    for action in frame.actions {
        enqueue(tx, shared, Action::Feature(action));
    }
    for intent in frame.lanes {
        // A confirmation chosen from a thread's menu, and what came of a lane dropped on a lead
        // (its confirmation or its refusal), is drawn by the Lanes tab.
        if matches!(
            intent,
            features::lanes::LaneIntent::Close { .. }
                | features::lanes::LaneIntent::Drop { .. }
                | features::lanes::LaneIntent::DropRefused { .. }
        ) {
            shared.features.reveal(features::FeatureId::Lanes);
        }
        if let Some(lanes) = shared.features.lanes_mut() {
            lanes.enqueue_sidebar(intent);
        }
    }
    for intent in frame.pull_requests {
        // The "Link PR…" dialog chosen from a thread's menu is drawn by the Pull requests tab.
        if matches!(
            intent,
            features::pull_requests::PullRequestIntent::OpenLink(_)
        ) {
            shared.features.reveal(features::FeatureId::PullRequests);
        }
        if let Some(pull_requests) = shared.features.pull_requests_mut() {
            pull_requests.enqueue_sidebar(intent);
        }
    }
    for intent in frame.report_problem {
        if let Some(improvement) = shared.features.improvement_mut() {
            improvement.enqueue_report(intent);
        }
    }
    let mut opened = false;
    for navigation in frame.navigation {
        opened |= apply_navigation(tx, shared, project, selected, navigation);
    }
    opened
}

/// Change the selection as a click on the built-in selector would. Returns whether a new
/// conversation was opened. Nothing is sent for one: the core learns of the thread when
/// its first message is.
fn apply_navigation(
    tx: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut Shared,
    project: &mut Option<ProjectId>,
    selected: &mut Option<ThreadId>,
    navigation: Navigation,
) -> bool {
    let previous = (project.clone(), selected.clone());
    if let Some(project) = project
        .as_ref()
        .filter(|id| id.as_str() != workbench_protocol::conversation::SETUP_PROJECT_ID)
    {
        let thread = selected.clone().filter(|thread| {
            shared
                .cache
                .threads
                .get(thread.as_str())
                .is_some_and(|summary| &summary.project == project)
        });
        shared.last_ordinary_selection = Some(persistence::SavedSelection {
            project: project.clone(),
            thread,
        });
    }
    let opened = match navigation {
        Navigation::SelectProject(id) => {
            *project = Some(id);
            *selected = None;
            false
        }
        Navigation::SelectThread {
            project: id,
            thread,
        } => {
            *project = Some(id);
            *selected = Some(thread.clone());
            // While the cut is replaced, the first page is read by the frame that follows the
            // install, for the thread that is selected then.
            if !shared.syncing() {
                enqueue(tx, shared, Action::History(thread, None, false));
            }
            false
        }
        Navigation::NewConversation(id) => {
            // One unsent conversation per project: opening it again returns to its draft.
            // A browser tab keeps the id of the one it has open, so that its draft is found again
            // after a reload; an id the core has a thread of by now is not one to open again.
            if !shared.new_conversations.contains_key(&id) {
                let kept = web_shell::drafts::new_conversation(&id)
                    .filter(|kept| !shared.cache.threads.contains_key(kept.as_str()));
                let made = kept
                    .unwrap_or_else(|| ThreadId::new(uuid::Uuid::new_v4().to_string()).unwrap());
                web_shell::drafts::keep_new_conversation(&id, &made);
                shared.new_conversations.insert(id.clone(), made);
            }
            let thread = shared.new_conversations[&id].clone();
            *project = Some(id);
            *selected = Some(thread);
            true
        }
    };
    if previous.0 != *project || previous.1 != *selected {
        shared.conversation_selection_epoch += 1;
    }
    shared.selected_thread.clone_from(selected);
    shared
        .features
        .follow_selection(project.as_ref(), selected.as_ref());
    conversation::queue_selected(shared, selected.as_ref());
    opened
}

/// Once connected with nothing selected, select what the session file kept: its thread
/// when the core still has it in that project, else its project, else nothing. A
/// selection made first wins, and the kept one is dropped.
fn restore_selection(
    tx: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut Shared,
    project: &mut Option<ProjectId>,
    selected: &mut Option<ThreadId>,
    pending: &mut Option<persistence::SavedSelection>,
) {
    if project.is_some() || selected.is_some() {
        *pending = None;
        return;
    }
    if !shared.connected {
        return;
    }
    let Some(saved) = pending.take() else {
        return;
    };
    let thread = saved.thread.filter(|thread| {
        shared
            .cache
            .threads
            .get(thread.as_str())
            .is_some_and(|summary| summary.project == saved.project)
    });
    let navigation = match thread {
        Some(thread) => Navigation::SelectThread {
            project: saved.project,
            thread,
        },
        None if shared.cache.projects.contains_key(saved.project.as_str()) => {
            Navigation::SelectProject(saved.project)
        }
        None => return,
    };
    apply_navigation(tx, shared, project, selected, navigation);
}

pub(crate) const WAIT_FOR_SEND_TO_ATTACH: &str =
    "Wait for the message to be sent before attaching files";

/// Register local input before making it visible to the asynchronous actor. Says whether the
/// action is in the queue.
pub fn enqueue(
    tx: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut Shared,
    action: Action,
) -> bool {
    #[cfg(test)]
    if shared.syncing() {
        let offered = match &action {
            Action::Feature(feature) => match feature.request {
                features::FeatureRequest::Command(_) => Some((feature.feature, "command")),
                features::FeatureRequest::Query(_) => Some((feature.feature, "query")),
            },
            Action::Data(data) => Some((
                data.feature,
                match data.request {
                    features::data::DataRequest::Start(_) => "data-start",
                    features::data::DataRequest::Cancel => "data-cancel",
                },
            )),
            Action::Html(html) => Some((
                features::FeatureId::Browser,
                match html {
                    connection::html_artifact::HtmlAction::Read(..) => "html-read",
                    connection::html_artifact::HtmlAction::Snapshot(..) => "html-snapshot",
                    connection::html_artifact::HtmlAction::Cancel(_) => "html-cancel",
                },
            )),
            _ => None,
        };
        shared.offered_while_syncing.extend(offered);
    }
    if let Action::Command { command, .. } = &action {
        shared.clicks.pressed(command, &shared.cache);
    }
    if shared.syncing() {
        match &action {
            // The cut these were made on is being replaced: nothing that changes state is
            // sent, the input they came from is kept, and the person is told it was not sent.
            Action::Command { .. } | Action::CleanStop { .. } => {
                connection::refuse_in(shared, action);
                return false;
            }
            Action::Feature(feature)
                if matches!(feature.request, features::FeatureRequest::Command(_)) =>
            {
                connection::refuse_in(shared, action);
                return false;
            }
            // A conversation's own reads are not made from a cut that is going away, and are
            // not recorded as asked: the new cut is asked what it needs. (The frame does not
            // make them in the first place; this keeps one that was clicked from being lost
            // in the queue.)
            Action::History(..)
            | Action::Body(_)
            | Action::ApprovalInput(_)
            | Action::QuestionContext { .. }
            | Action::OldQuestions { .. }
            | Action::ShellOutput { .. }
            | Action::Receipts(_) => return false,
            _ => {}
        }
    }
    match &action {
        Action::Command {
            command,
            draft: Some((thread, _)),
        } => {
            if !shared.can_send(thread) {
                if let Some(submission) = shared.desktop_bubble(command) {
                    shared
                        .web_outbox
                        .desktop_refused(&submission, connection::HELD_FILES_NOT_READY);
                }
                return false;
            }
            shared.sending.insert(thread.clone());
            // A browser tab empties the composer when a message goes out, and the words wait in a
            // bubble under the conversation (see `web_shell::outbox`).
            if shared.web_outbox.is_active()
                && let Some((chat_thread, text, submission)) = web_message(command)
                && chat_thread.as_str() == thread
            {
                shared.web_outbox.begin(chat_thread, text, Some(submission));
                if let Some(draft) = shared.drafts.get_mut(thread) {
                    draft.clear();
                }
            }
        }
        Action::Upload {
            project,
            thread,
            file,
            ..
        } => {
            if shared.sending.contains(thread.as_str()) {
                WAIT_FOR_SEND_TO_ATTACH.clone_into(&mut shared.status);
                return false;
            }
            let drafts = shared.attachment_drafts.get(thread.as_str());
            let fresh =
                drafts.is_none_or(|drafts| drafts.iter().all(|draft| draft.id != file.draft_id));
            if file.bytes.len() > workbench_protocol::conversation::ATTACHMENT_FILE_BYTES as usize
                || (fresh
                    && drafts.is_some_and(|drafts| {
                        drafts.len() >= 32
                            || drafts
                                .iter()
                                .map(|draft| draft.file.bytes.len())
                                .sum::<usize>()
                                + file.bytes.len()
                                > 64 * 1024 * 1024
                    }))
            {
                shared.status =
                    "Attachment draft limit reached (8 MiB per file, 32 files / 64 MiB per thread)"
                        .into();
                return false;
            }
            let syncing = shared.syncing();
            let image = shared.attachment_draft(project.clone(), thread.as_str(), file.clone());
            if image.uploading || image.reference.is_some() {
                return false;
            }
            if syncing {
                // Kept in the composer, not uploaded from a cut that is being replaced.
                shared.status = NOT_SENT_SYNCING.into();
                return false;
            }
            image.uploading = true;
        }
        Action::Receipts(thread) => shared.cache.receipts_loading(thread.as_str()),
        // One read per job and projection: with no session to answer it, the next
        // projection is asked when a card shows the job again.
        Action::ShellOutput { request, .. } => {
            if !shared.connected
                || !shared
                    .cache
                    .shell_output_begin(&transcript_shell_output::key_of_request(request))
            {
                return false;
            }
        }
        Action::History(thread, None, false) => {
            // No session can consume this read. The selected thread is asked for
            // after the next projection, even when selection happened offline.
            if !shared.connected {
                return false;
            }
            shared.cache.history_requested(thread.as_str());
        }
        // A run read again from its newest page, after an older read failed or its first page
        // did: that read is out until the page answers, so no Retry is offered meanwhile.
        Action::History(_, Some((run, _)), false) => {
            if shared.cache.older_read_failed(run.as_str())
                || shared.cache.run_read_failed(run.as_str())
            {
                shared.cache.older_asked(run.as_str());
            }
        }
        // One ask per scope at a time: the page it returns moves the cursor on.
        Action::History(thread, run, true) => {
            let id = run
                .as_ref()
                .map_or(thread.as_str(), |(run, _)| run.as_str());
            if shared.cache.older_loading(id) {
                return false;
            }
            shared.cache.older_asked(id);
        }
        _ => (),
    }
    let Err(error) = tx.try_send(action) else {
        return true;
    };
    {
        let action = error.into_inner();
        if let Action::Command { command, .. } = &action {
            shared.clicks.unsent(command);
        }
        match action {
            Action::Data(action) => {
                if shared.features.data.current(&action) {
                    shared.features.data_notice(
                        action.feature,
                        action.tag,
                        features::data::DataNotice::Failed(features::FeatureError::new(
                            "client queue is full or closed",
                        )),
                    );
                }
            }
            Action::Feature(action) => {
                shared
                    .features
                    .refuse(&action, "client queue is full or closed");
            }
            Action::Html(
                connection::html_artifact::HtmlAction::Read(scope, _)
                | connection::html_artifact::HtmlAction::Snapshot(scope, _),
            ) => {
                shared.features.html_read(
                    scope,
                    Err(connection::html_artifact::HtmlReadError::Cancelled),
                );
            }
            Action::Command {
                command,
                draft: Some((thread, _)),
            } => {
                shared.sending.remove(&thread);
                if shared.web_outbox.is_active() {
                    shared.web_unsent(&thread, QUEUE_FULL);
                } else if let Some(submission) = shared.desktop_bubble(&command) {
                    shared.web_outbox.desktop_refused(&submission, QUEUE_FULL);
                }
            }
            Action::Upload {
                project,
                thread,
                file,
                ..
            } => {
                shared
                    .attachment_draft(project, thread.as_str(), file)
                    .uploading = false;
            }
            Action::Receipts(thread) => shared
                .cache
                .receipts_read(thread.as_str(), Err(QUEUE_FULL.into())),
            // Not asked again in this projection: the card says the output is unavailable.
            Action::ShellOutput { request, .. } => shared.cache.shell_tails.failed(
                &transcript_shell_output::key_of_request(&request),
                QUEUE_FULL.into(),
            ),
            Action::History(thread, None, false) => shared.cache.history_not_asked(thread.as_str()),
            // The run's first page was not asked for: the next frame asks again. A read
            // again of a run already kept leaves its pages and its failure to retry.
            Action::History(_, Some((run, _)), false) => {
                let run = run.as_str();
                if !shared.cache.older_loading(run) {
                    shared.cache.forget_run(run);
                } else if shared.cache.run_read_failed(run) {
                    shared.cache.run_failed(run);
                } else {
                    shared.cache.older_failed(run);
                }
            }
            Action::History(thread, run, true) => shared.cache.older_not_asked(
                run.as_ref()
                    .map_or(thread.as_str(), |(run, _)| run.as_str()),
            ),
            _ => (),
        }
        shared.status = QUEUE_FULL.into();
    }
    false
}

fn enqueue_web_bodies(
    tx: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut Shared,
    ids: Vec<BodyId>,
) {
    use tokio::sync::mpsc::error::TrySendError;

    // Keep the serial reader fed without making a user action compete with
    // up to a whole queue's worth of automatic reads.
    const AUTO_READ_WINDOW: usize = 8;
    if !shared.connected
        || shared.syncing()
        || shared.cache.web_body_reads_deferred
        || tx.is_closed()
    {
        return;
    }
    for id in ids {
        if !shared.cache.wants_web_body(id.as_str()) {
            continue;
        }
        if tx.max_capacity() - tx.capacity() >= AUTO_READ_WINDOW {
            shared.cache.web_body_reads_deferred = true;
            break;
        }
        let key = id.to_string();
        match tx.try_send(Action::Body(id)) {
            Ok(()) => shared.cache.web_body_queued(key),
            Err(TrySendError::Full(_)) => {
                // Re-evaluate what is wanted (the view or Find may have changed)
                // when the actor consumes an action, not by polling.
                shared.cache.web_body_reads_deferred = true;
                break;
            }
            Err(TrySendError::Closed(_)) => break,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl eframe::App for CoreClientApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.screen
            .conversation
            .attachment_io
            .configure_window(frame);
        self.screen.logic(ctx);
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.screen.raw_input_hook(raw_input);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.screen.ui(ui);
    }

    /// As the window closes, before the connection is shut down.
    fn on_exit(&mut self) {
        // The clipboard worker holds the window's display, which closes with it.
        self.screen.conversation.attachment_io.shutdown_clipboard();
        self.screen.save_state();
    }
}

impl CoreClientScreen {
    /// eframe calls logic without any UI pass while the native window is minimized.
    /// Keep the two maintenance paths disjoint, including a minimized root whose
    /// visible child viewport causes eframe to call both logic and ui.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn logic(&mut self, ctx: &egui::Context) {
        // A close request is answered here too: eframe calls only `logic` for a window that is
        // covered, and closes it without a question unless something cancels the request.
        #[cfg(not(target_arch = "wasm32"))]
        self.close_after_update(ctx);
        self.close.observe(ctx);
        // A stop may take long: a window covered or minimized meanwhile still closes.
        self.close.close_when_stopped(
            ctx,
            &self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clean_stop,
        );
        if !ctx.input(|input| input.viewport().minimized.unwrap_or(false)) {
            return;
        }
        let mut shared = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selection = Selection {
            project: self.project.clone(),
            thread: self.selected.clone(),
        };
        let s = &mut *shared;
        let view = FeatureView {
            connected: s.connected,
            reads_held: s.syncing(),
            capabilities: &s.capabilities,
            cache: &s.cache,
            selection: &selection,
        };
        let frame = s.features.maintain_minimized(view);
        // The log diffs the cache once per pass, so it sees what changes while minimized.
        self.notifications.observe(&s.cache);
        let _ = apply_frame(
            &self.actions,
            &mut shared,
            &mut self.project,
            &mut self.selected,
            frame,
        );
    }

    /// An Update that handed over to the new window closes this one by the close question's own
    /// path, so that the close request it causes is let through instead of asked about.
    #[cfg(not(target_arch = "wasm32"))]
    fn close_after_update(&mut self, ctx: &egui::Context) {
        let handed_over = std::mem::take(
            &mut self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .update
                .close_window,
        );
        if handed_over {
            self.close.close_window(ctx);
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        if let Some(state) = self.restore.take() {
            self.apply_restore(state);
        }
        let minimized = ui.input(|input| input.viewport().minimized.unwrap_or(false));
        #[cfg(not(target_arch = "wasm32"))]
        self.close_after_update(ui.ctx());
        self.close.observe(ui.ctx());
        let layout = self
            .web
            .as_ref()
            .map(|web| web.layout(ui.ctx().content_rect().size()));
        let compact_layout = layout == Some(web_shell::Layout::Compact);
        if let (Some(web), Some(layout)) = (self.web.as_mut(), layout) {
            web.begin_frame(ui.ctx(), layout);
        }
        self.side.begin_frame(ui.ctx(), &self.dock);
        let mut effects = Vec::new();
        let mut shared = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Before anything else of this pass: the pass before drew it as sending.
        if let Some(held) = self.conversation.held.take() {
            shared.flush_held(&self.actions, held);
        }
        if self.web.is_some() {
            self.conversation
                .flush_web_composer(ui.ctx(), &mut shared.drafts);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if shared
            .update
            .handoff
            .as_mut()
            .is_some_and(|h| h.window_drawn())
        {
            shared.changed.notify_waiters();
        }
        // The snapshot is in the cache before `connected` is set, and the selection is
        // read below, so the features see it in this frame.
        restore_selection(
            &self.actions,
            &mut shared,
            &mut self.project,
            &mut self.selected,
            &mut self.pending_selection,
        );
        if let Some(web) = self.web.as_mut() {
            follow_web_route(
                web,
                layout,
                &self.actions,
                &mut shared,
                &mut self.project,
                &mut self.selected,
                &mut self.dock,
                &mut self.side,
            );
            web_shell::set_decisions_count(ui.ctx(), decisions::counts(&shared.cache).total());
        }
        let selection_at_start = (self.project.clone(), self.selected.clone());
        // Over the window even while no core is connected: it is about builds, not the core.
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(notice) = &mut shared.update.notice {
            notice.show_banner(ui);
        }
        if self.pending_run_tab_prune && shared.connected {
            self.pending_run_tab_prune = false;
            let threads = &shared.cache.threads;
            self.run_tabs
                .prune_hidden(|thread| threads.contains_key(thread.as_str()));
        }
        let released = {
            let lanes_shown = shared.features.is_shown(
                features::FeatureId::Lanes,
                shared.connected,
                &shared.capabilities,
            );
            let lanes = shared
                .features
                .lanes()
                .filter(|_| lanes_shown)
                .map(|lanes| lanes as &dyn subagent_panes::scope::LaneSource);
            self.subagents
                .sync(self.selected.as_ref(), &shared.cache, lanes)
        };
        let lane_intents = self.subagents.take_intents();
        // Only a connected client reads lanes for the tab; the lookups come again while a
        // lane is unread, so none is lost by dropping them here.
        if shared.connected
            && !lane_intents.is_empty()
            && let Some(lanes) = shared.features.lanes_mut()
        {
            for intent in lane_intents {
                lanes.enqueue_sidebar(intent);
            }
            ui.ctx().request_repaint();
        }
        if shared.connected {
            Self::follow_subagents(&self.subagents, &mut self.run_tabs, &mut shared);
        }
        for feature in shared.features.take_focus() {
            if self.web.is_some() && !web_shell::allow::feature_allowed(feature) {
                continue;
            }
            let tab = shell::CoreTab::Feature(feature);
            self.side.reveal(&mut self.dock, tab);
            shell::focus(&mut self.dock, tab);
            if let (true, Some(web)) = (compact_layout, self.web.as_mut()) {
                web.follow_tab(tab, self.selected.as_ref());
            }
        }
        self.conversation.follow_projection(shared.projection);
        let titles = shared.features.titles();
        let mut placeholders = shared.features.placeholders();
        if self.web.is_some() {
            // What the Web does not offer is listed by no menu, as a placeholder is not.
            placeholders.extend(web_shell::allow::denied_features());
        }
        let unsupported = shared.features.unsupported_notes();
        let now = web_time::Instant::now();
        let sync_now = self.clock();
        let syncing_now = shared.syncing();
        let sync_shown = shared.sync_visible(sync_now);
        set_sync_state(ui.ctx(), syncing_now, sync_shown);
        let due = {
            let s = &mut *shared;
            s.awaiting_threads
                .retain(|thread, _| !s.cache.threads.contains_key(thread.as_str()));
            let due = s.clicks.observe(&s.cache, s.projection, sync_now);
            click_ops::publish(ui.ctx(), &s.clicks);
            due
        };
        if let Some(wait) = due.wait {
            ui.ctx().request_repaint_after(wait);
        }
        // A read that finds the queue full is asked for again by the frame that the next
        // published change brings.
        if shared.connected && !syncing_now {
            for read in due.reads {
                let (target, seq) = (read.target.clone(), read.seq);
                if enqueue(&self.actions, &mut shared, Action::ReadClickTarget(read)) {
                    shared.clicks.reread_queued(&target, seq);
                }
            }
        }
        if let Some(wait) = shared.sync_wait(sync_now) {
            // Short ones are never drawn: the frame that comes when it would be shown is the
            // only one that tells.
            ui.ctx().request_repaint_after(wait);
        }
        let diagnostics = shared
            .connected
            .then(|| shared.features.diagnostics())
            .flatten();
        let today_cost = diagnostics.and_then(|diagnostics| diagnostics.today_cost());
        let quotas = diagnostics.map_or(&[][..], |diagnostics| diagnostics.quotas.profiles());
        // Nothing is read while the cut is replaced, so a read that is due does not wake the
        // screen: the install does.
        let diagnostics_wake = diagnostics.filter(|_| !syncing_now);
        if let Some(wait) = diagnostics_wake.and_then(|d| d.quotas.refresh_in(now)) {
            ui.ctx().request_repaint_after(wait);
        }
        if let Some(wait) = diagnostics_wake.and_then(|d| d.today_refresh_in(now)) {
            ui.ctx().request_repaint_after(wait);
        }
        let stats = diagnostics.and_then(|diagnostics| diagnostics.system_stats());
        // The one-column Web has a top bar instead of the footer.
        if !compact_layout {
            if self.web.is_some()
                && let Some(notice) = shared.reload_notice
            {
                web_shell::reload_banner(ui, notice);
            }
            let footer = egui::Panel::bottom("core-footer")
                .resizable(false)
                .frame(egui::Frame::NONE.inner_margin(egui::vec2(6.0, 3.0)))
                .show(ui, |ui| {
                    shell::footer(
                        ui,
                        shell::FooterState {
                            quotas,
                            stats,
                            today_cost,
                            status: &shared.status,
                            status_detail: shared.status_detail.as_deref(),
                            connected: shared.connected,
                            outcome_unknown: &shared.outcome_unknown,
                            unsupported: &unsupported,
                            titles: &titles,
                            placeholders: &placeholders,
                            sides: self.side.toggles(&self.dock),
                            report_mark: shared
                                .features
                                .improvement()
                                .map_or_else(Default::default, |feature| feature.report_mark()),
                        },
                        &mut effects,
                    );
                });
            drawn::record(ui, drawn::Part::Footer, footer.response.rect);
        }
        let mut save_now = false;
        // Ctrl+K, and while the search is open every key belongs to it, not to the chords.
        self.thread_search
            .begin_frame(ui.ctx(), self.project.as_ref());
        let find_target = if self.thread_search.is_open()
            || self.local.terminal_focused()
            || features::browser::page_has_focus(ui.ctx())
        {
            None
        } else {
            let focused = self.dock.find_active_focused().map(|(_, tab)| *tab);
            match focused {
                Some(shell::CoreTab::Run(id)) => self
                    .run_tabs
                    .get(id)
                    .map(|tab| find::Target::Run(tab.run.clone())),
                _ => self
                    .selected
                    .clone()
                    .filter(|thread| {
                        self.project.as_ref().is_none_or(|project| {
                            shared.new_conversations.get(project) != Some(thread)
                        })
                    })
                    .map(find::Target::Thread),
            }
        };
        let opens_in_conversation = matches!(find_target, Some(find::Target::Thread(_)));
        if self.conversation.find_begin_frame(ui.ctx(), find_target) == find::Change::Opened
            && opens_in_conversation
        {
            effects.push(shell::Effect::Open(shell::CoreTab::Conversation));
        }
        // The core is asked to search the text of the project's threads for the query
        // the modal holds; closing the modal, a blank query or a lost connection drops it.
        let search_scope = shared
            .connected
            .then(|| self.thread_search.scope())
            .flatten();
        if let Some(workspace) = shared.features.workspace_mut() {
            workspace.want_search(search_scope);
        }
        let chord = if self.thread_search.is_open() {
            None
        } else {
            ui.input(|input| self.keymap.action_for_input(input))
        };
        match chord {
            Some(KeyAction::FocusAgentPane) => {
                effects.push(shell::Effect::Open(shell::CoreTab::Conversation));
            }
            // The Terminal starts folded, so its chord also opens it.
            Some(KeyAction::FocusTerminalPane) => {
                effects.push(shell::Effect::Open(shell::CoreTab::Terminal));
            }
            Some(KeyAction::ResetLayout) => effects.push(shell::Effect::ResetLayout),
            Some(KeyAction::SaveLayout) => save_now = true,
            Some(KeyAction::CycleAgentRole) | None => {}
        }
        let selection = Selection {
            project: self.project.clone(),
            thread: self.selected.clone(),
        };
        let thread_usage = shared
            .connected
            .then(|| shared.features.diagnostics())
            .flatten()
            .zip(selection.thread.as_ref())
            .and_then(|(diagnostics, thread)| diagnostics.thread_usage(thread).cloned());
        let (thread_wall, wall_now) = shared
            .connected
            .then(|| shared.features.diagnostics())
            .flatten()
            .map_or((None, web_time::Instant::now()), |diagnostics| {
                (
                    selection
                        .thread
                        .as_ref()
                        .and_then(|thread| diagnostics.thread_wall(thread)),
                    diagnostics.now(),
                )
            });
        let project_name = selection
            .project
            .as_ref()
            .map(|project| project_name(&shared, project))
            .unwrap_or_default();
        self.notifications.observe(&shared.cache);
        let roots = local::LocalRoots::resolve(
            &selection,
            shared
                .features
                .workspace()
                .map(|workspace| workspace.model()),
            &shared.cache,
        );
        // Shells are ended against the projects the sidebar lists, and only once a
        // listing completed: the snapshot's projects miss those added since.
        let projects = shared
            .connected
            .then(|| {
                shared
                    .features
                    .workspace()
                    .and_then(|workspace| workspace.model().projects.as_deref())
            })
            .flatten();
        self.local.begin_frame(ui.ctx(), roots, projects);
        self.conversation.begin_frame();
        let link_base = self.local.workspace().map(std::path::Path::to_path_buf);
        let workspace_rect = ui.available_rect_before_wrap();
        // A Shift+click on a tab was taken out of the input before egui read it, so the tab
        // closes now, before the dock can bring it forward or draw it.
        let shift_closes = tab_close::ShiftClose::with(ui.ctx(), |close| {
            close.begin_frame();
            close.take_closes()
        });
        shell::close_tabs(&mut self.dock, &shift_closes);
        for dock in self.side.docks_mut() {
            shell::close_tabs(dock, &shift_closes);
        }
        let mut fronts: Vec<shell::CoreTab> = self
            .dock
            .iter_leaves()
            .filter_map(|(_, leaf)| leaf.tabs.get(leaf.active.0).copied())
            .collect();
        fronts.extend(self.side.peeked_fronts());
        let mut compact_out = None;
        let mut frame = {
            let s = &mut *shared;
            let held_transcript = selection
                .thread
                .as_ref()
                .filter(|thread| matches!(s.transcript_cut(thread), TranscriptCut::Held(_)))
                .and(s.previous_transcript.as_ref());
            let view = FeatureView {
                connected: s.connected,
                reads_held: s.syncing(),
                capabilities: &s.capabilities,
                cache: &s.cache,
                selection: &selection,
            };
            let mut pass = s.features.begin_dock_pass(minimized, view);
            let mut escalation = pass
                .settings()
                .map(|settings| settings.escalation_view())
                .unwrap_or_default();
            escalation.tool_sandbox = s.cache.tool_sandbox;
            let root = shell::selected_root(&pass, &selection);
            let thread = selection.thread.as_ref();
            let current = thread
                .and_then(|thread| conversation::current_root(&s.cache, thread, root.as_ref()));
            pass.observe_usage_root(root.as_ref().or_else(|| current.map(|run| &run.id)));
            let root_model = thread
                .zip(root.as_ref().or_else(|| current.map(|run| &run.id)))
                .and_then(|(thread, root)| {
                    let execution = pass.execution_mut()?;
                    let live = current.is_some_and(|run| {
                        &run.thread == thread && conversation::is_active(run.phase)
                    });
                    execution.root_model(thread, root, live).map(str::to_owned)
                });
            self.attention
                .observe(thread, current, &s.cache, &self.run_tabs);
            self.attention.observe_listed(
                self.subagents.finished().iter().map(|entry| &entry.run),
                &s.cache,
            );
            // Whether the Subagents tab is drawn is found out again by this frame's dock.
            self.subagents.begin_frame();
            // A conversation whose thread is not listed yet takes no other message.
            let sending = if s.awaiting_threads.is_empty() {
                std::borrow::Cow::Borrowed(&s.sending)
            } else {
                std::borrow::Cow::Owned(
                    s.sending
                        .iter()
                        .chain(s.awaiting_threads.keys())
                        .cloned()
                        .collect(),
                )
            };
            let mut viewer = shell::Viewer {
                pass: &mut pass,
                titles: &titles,
                conversation: &mut self.conversation,
                io: conversation::ConversationIo {
                    cache: &s.cache,
                    held_transcript,
                    connected: s.connected,
                    escalation,
                    drafts: &mut s.drafts,
                    attachment_drafts: &s.attachment_drafts,
                    new_conversations: &s.new_conversations,
                    project_name: &project_name,
                    awaiting_threads: &s.awaiting_threads,
                    sending: &sending,
                    loading_attachments: &s.loading_attachments,
                    link_base: link_base.as_deref(),
                    root_model: root_model.as_deref(),
                    thread_usage: thread_usage.as_ref(),
                    thread_wall,
                    now: wall_now,
                    branching: &s.branching,
                    web_outbox: &s.web_outbox,
                    projection: s.projection,
                    epoch: s.cache.cursor().map(|cursor| cursor.core_epoch),
                    continue_outcomes: &s.continue_outcomes,
                    syncing: syncing_now,
                    sync_shown,
                    frame_at: sync_now,
                },
                selection: &selection,
                effects: &mut effects,
                notifications: &mut self.notifications,
                run_tabs: &self.run_tabs,
                local: &mut self.local,
                attention: &mut self.attention,
                subagents: &mut self.subagents,
                fronts: &fronts,
                last_view_tab: None,
                view_tabs_right: None,
                closes: Vec::new(),
            };
            // One column, or the page that says management is off (in either layout).
            if let Some(web) = self
                .web
                .as_mut()
                .filter(|web| compact_layout || *web.route() == web_shell::Route::Admin)
            {
                let route = web.route().clone();
                let missing = match route.thread() {
                    Some(thread) => {
                        s.connected
                            && !syncing_now
                            && !s.cache.threads.contains_key(thread.as_str())
                            && !s.new_conversations.values().any(|new| new == thread)
                            && !s.awaiting_threads.contains_key(thread.as_str())
                    }
                    None => false,
                };
                compact_out = Some(web_shell::compact::show(
                    ui,
                    &mut viewer,
                    web_shell::compact::Input {
                        route: &route,
                        selection: &selection,
                        connected: s.connected,
                        status: &s.status,
                        stop_notice: s.stop_notice.as_deref(),
                        reload_notice: s.reload_notice,
                        missing,
                    },
                    &mut web.thread_lists,
                ));
            } else {
                let mut side_events = Vec::new();
                for side in side_panes::Side::BOTH {
                    if let Some(tabs) = self
                        .side
                        .stashed(side)
                        .map(|column| viewer.rail_tabs(column))
                    {
                        self.side.show_rail(ui, side, &tabs, &mut side_events);
                    }
                }
                self.side.apply(&mut self.dock, side_events.drain(..));
                let dock_rect = ui.available_rect_before_wrap();
                let left_edge = side_panes::SidePanes::left_edge(&self.dock);
                viewer.last_view_tab =
                    shell::FoldedView::prepare(&mut self.dock, &mut self.folded_view);
                let style = crate::theme::dock::dock_style(ui.style());
                let bar = style.tab_bar.clone();
                egui_dock::DockArea::new(&mut self.dock)
                    .id(egui::Id::unique(side_panes::DOCK_ID))
                    .style(style)
                    .show_leaf_close_all_buttons(false)
                    .show_inside(ui, &mut viewer);
                if let Some(right) = viewer.view_tabs_right {
                    self.folded_view = shell::FoldedView::measure(
                        self.folded_view.take(),
                        &self.dock,
                        ui,
                        right,
                        &bar,
                    );
                }
                let closes = std::mem::take(&mut viewer.closes);
                shell::close_tabs(&mut self.dock, &closes);
                if !closes.is_empty() {
                    ui.ctx().request_repaint();
                }
                self.side
                    .show_fold_buttons(ui, &self.dock, &mut side_events);
                self.side
                    .fold_on_narrowest_drag(ui.ctx(), &self.dock, left_edge, &mut side_events);
                self.side
                    .show_peeks(ui.ctx(), dock_rect, &mut viewer, &mut side_events);
                let closes = std::mem::take(&mut viewer.closes);
                for dock in self.side.docks_mut() {
                    shell::close_tabs(dock, &closes);
                }
                if !closes.is_empty() {
                    ui.ctx().request_repaint();
                }
                self.side.apply(&mut self.dock, side_events.drain(..));
            }
            pass.render_overlays(ui.ctx());
            if !minimized {
                // The Web offers neither a clean stop nor an update.
                let available = cfg!(not(target_arch = "wasm32"))
                    && s.connected
                    && s.capabilities.contains(&Capability::SafeRestart);
                #[cfg(not(target_arch = "wasm32"))]
                let update_busy = s.update.busy();
                #[cfg(target_arch = "wasm32")]
                let update_busy = false;
                s.clean_stop.show_modal(
                    ui.ctx(),
                    clean_stop::ModalState {
                        connected: s.connected,
                        syncing: syncing_now,
                        update_busy,
                    },
                    available,
                    s.projection,
                    &self.actions,
                    #[cfg(not(target_arch = "wasm32"))]
                    &mut s.update,
                );
                let (mut running, mut waiting) = (0, 0);
                for thread in s.cache.threads.values() {
                    match thread.state {
                        workbench_protocol::views::ThreadState::Running => running += 1,
                        workbench_protocol::views::ThreadState::WaitingForUser
                        | workbench_protocol::views::ThreadState::WaitingForApproval => {
                            waiting += 1
                        }
                        _ => {}
                    }
                }
                self.close.show(
                    ui.ctx(),
                    &mut s.clean_stop,
                    close_confirm::CloseFacts {
                        connected: s.connected,
                        syncing: syncing_now,
                        offered: available,
                        projection: s.projection,
                        running,
                        waiting,
                    },
                    &self.actions,
                );
            }
            pass.finish(ui)
        };
        self.conversation.end_frame();
        launch_progress::show(ui.ctx(), workspace_rect, &shared, &mut effects);
        if sync_shown {
            sync_band::show(ui.ctx(), workspace_rect);
        }
        self.window_rects.track(&self.dock, ui.ctx());
        effects.extend(frame.settings.iter().cloned().map(shell::Effect::Settings));
        if frame.open_discord_pane {
            effects.push(shell::Effect::Open(shell::CoreTab::Discord));
        }
        effects.extend(frame.open_decision.take().map(shell::Effect::OpenDecision));
        if frame.open_plan {
            effects.push(shell::Effect::Open(shell::CoreTab::Plan));
        }
        if frame.open_conversation {
            effects.push(shell::Effect::Open(shell::CoreTab::Conversation));
        }
        if !frame.lanes.is_empty()
            || !frame.pull_requests.is_empty()
            || !frame.report_problem.is_empty()
        {
            // What a lane menu chose is sent in the lanes feature's next pass.
            ui.ctx().request_repaint();
        }
        effects.extend(
            std::mem::take(&mut frame.settings)
                .into_iter()
                .map(shell::Effect::Settings),
        );
        // The board's lane pages leave the frame here: they are not effects, and only say what
        // the next pictures' evictions spare.
        let lane_pages = std::mem::take(&mut frame.lane_pages);
        effects.extend(
            std::mem::take(&mut frame.cards)
                .into_iter()
                .map(ref_chips::CardCandidate::effect),
        );
        let web_reset = self.web.is_some()
            && effects
                .iter()
                .any(|effect| matches!(effect, shell::Effect::ResetLayout));
        if self.web.is_some() {
            // What the Web does not offer is dropped here, before anything is opened or started.
            effects.retain(web_shell::allow::effect_allowed);
        }
        if apply_frame(
            &self.actions,
            &mut shared,
            &mut self.project,
            &mut self.selected,
            frame,
        ) {
            // A new conversation shows in front of the other tabs, ready to type in.
            effects.push(shell::Effect::Open(shell::CoreTab::Conversation));
            self.conversation.request_composer_focus();
            ui.ctx().request_repaint();
        }
        if effects.iter().any(|effect| {
            matches!(
                effect,
                shell::Effect::Goal(_)
                    | shell::Effect::AskBtw { .. }
                    | shell::Effect::CloseBtw(_)
                    | shell::Effect::Queue(_)
                    | shell::Effect::Lane(_)
                    | shell::Effect::PullRequest(_)
                    | shell::Effect::PullRequestChip(_)
                    | shell::Effect::OpenArtifact(_)
                    | shell::Effect::OpenInView(_)
                    | shell::Effect::OpenInDefaultApp(_)
                    | shell::Effect::CoreLifecycle
                    | shell::Effect::Settings(_)
                    | shell::Effect::ReportProblem
            )
        }) {
            // The goal or lane command leaves in its feature's next pass, and the settings
            // modal that was just opened reads its snapshot in it.
            ui.ctx().request_repaint();
        }
        if effects.iter().any(|effect| {
            matches!(
                effect,
                shell::Effect::Goal(_)
                    | shell::Effect::CloseBtw(_)
                    | shell::Effect::ModelChoice(..)
            )
        }) {
            // This frame is drawn again, so that it shows the control as waiting.
            ui.ctx().request_discard("show the press on its control");
        }
        // The page cards in view in this frame, every frame: a frame with none clears what was
        // wanted, so a card that scrolled away or a tab that went behind is not worked for.
        let mut shown: Vec<_> = Vec::new();
        for effect in &effects {
            if let shell::Effect::SnapshotCandidate(artifact) = effect
                && !shown.contains(artifact)
            {
                shown.push(artifact.clone());
            }
        }
        // The same for the image cards: a frame with none clears what was wanted. The pictures of
        // both kinds share one board, so the page cards in view are told to the image side too.
        let mut images: Vec<_> = Vec::new();
        for effect in &effects {
            if let shell::Effect::ImageCandidate(artifact) = effect
                && !images.contains(artifact)
            {
                images.push(artifact.clone());
            }
        }
        if !minimized {
            let s = &mut *shared;
            if s.features.confirm_pictures(
                &s.cache.card_snapshots,
                images.iter().chain(&shown),
                &lane_pages,
            ) {
                ui.ctx().request_repaint();
            }
        }
        if shared
            .features
            .image_candidates(ui.ctx(), images, shown.clone())
        {
            ui.ctx().request_repaint();
        }
        if shared.features.snapshot_candidates(shown) {
            ui.ctx().request_repaint();
        }
        // In one column an effect that opens a pane brings its screen forward.
        let opens_screen = compact_layout
            && effects.iter().any(|effect| {
                matches!(
                    effect,
                    shell::Effect::Open(_)
                        | shell::Effect::OpenDecision(_)
                        | shell::Effect::OpenContext(_)
                        | shell::Effect::OpenRun(_)
                )
            });
        for effect in effects {
            if waits_for_shown_pass(&effect) && ui.ctx().will_discard() {
                // The next pass judges it again.
                continue;
            }
            if matches!(effect, shell::Effect::ThemeSettings) {
                self.theme.open = true;
            }
            if let shell::Effect::OpenInDefaultApp(open) = effect {
                open_in_default_app(&mut shared, open, ui.ctx());
                continue;
            }
            apply_effect(
                &self.actions,
                &mut self.dock,
                &mut self.side,
                &mut self.conversation,
                &mut self.run_tabs,
                &self.subagents,
                &mut shared,
                effect,
            );
        }
        if web_reset {
            self.dock = shell::web_default_dock();
            shell::place_decisions(&mut self.dock, &mut self.side);
        }
        if opens_screen
            && let Some(tab) = self.dock.find_active_focused().map(|(_, tab)| *tab)
            && let Some(web) = self.web.as_mut()
        {
            web.follow_tab(tab, self.selected.as_ref());
        }
        let mut opener = conversation_links::Opener {
            tx: &self.actions,
            shared: &mut shared,
            project: &mut self.project,
            selected: &mut self.selected,
            dock: &mut self.dock,
        };
        for target in crate::panes::markdown_render::take_conversation_links(ui.ctx()) {
            opener.open(target);
        }
        opener.settle_lane();
        let shared_state: &mut Shared = &mut shared;
        shared_state.branching.settle(&shared_state.cache);
        if let Some(created) = shared.branching.take_created() {
            // The branch is shown when the person is still where they pressed; a person who
            // moved on keeps their screen.
            if self.selected.as_ref() == Some(&created.from) {
                let navigation = Navigation::SelectThread {
                    project: created.project,
                    thread: created.target,
                };
                apply_navigation(
                    &self.actions,
                    &mut shared,
                    &mut self.project,
                    &mut self.selected,
                    navigation,
                );
                ui.ctx().request_repaint();
            } else {
                shared.status = "Branch created".into();
            }
        }
        self.theme.apply_restored(ui.ctx());
        self.theme.show(ui.ctx());
        let search = match shared.features.workspace() {
            Some(workspace) => workspace.search_view(),
            None => features::workspace::SearchView::empty(),
        };
        let outcome = self.thread_search.show(ui.ctx(), &shared.cache, search);
        if let Some(request) = self.thread_search.take_request()
            && let Some(workspace) = shared.features.workspace_mut()
        {
            match request {
                thread_search::Request::Continue => workspace.continue_search(),
                thread_search::Request::Research => workspace.research(),
            }
        }
        if let Some(thread_search::Outcome::Open(row)) = outcome {
            let navigation = Navigation::SelectThread {
                project: row.project,
                thread: row.thread,
            };
            apply_navigation(
                &self.actions,
                &mut shared,
                &mut self.project,
                &mut self.selected,
                navigation,
            );
            shell::focus(&mut self.dock, shell::CoreTab::Conversation);
            if let (true, Some(web)) = (compact_layout, self.web.as_mut()) {
                web.follow_tab(shell::CoreTab::Conversation, self.selected.as_ref());
            }
        }
        let needs = conversation::settle_queue(
            &self.actions,
            &mut shared,
            &mut self.conversation,
            self.selected.as_ref(),
        );
        let receipts_asked = needs.receipts.is_some();
        if let Some(thread) = needs.receipts {
            enqueue(&self.actions, &mut shared, Action::Receipts(thread));
        }
        if needs.repaint || receipts_asked {
            ui.ctx().request_repaint();
        }
        // Closing a file tab or a reset layout drops its preview.
        let mut docks = vec![&self.dock];
        docks.extend(self.side.docks());
        self.local.sweep_files(ui.ctx(), &docks);
        // Closing a tab, a reset layout or another thread drops its run's history, unless
        // the Subagents tab or a tab in the dock still keeps it.
        let mut gone = self.run_tabs.sweep_with(
            &mut self.dock,
            &mut self.side.docks_mut(),
            self.selected.as_ref(),
        );
        self.side.prune();
        gone.extend(released);
        for run in gone {
            let kept =
                self.subagents.holds(&run) || self.run_tabs.shown().any(|(_, shown)| shown == &run);
            if !kept {
                shared.cache.forget_run(run.as_str());
            }
        }
        if save_now {
            self.save_with(&shared, true);
        }
        // A cut that is being replaced is read by nobody: the first page of the conversation, its
        // runs and its pages are asked for after the new one is installed, from what is selected
        // and shown then. Nothing is marked as asked meanwhile, so nothing here asks the frame
        // to come back for it.
        let syncing = shared.syncing();
        if shared.connected
            && !syncing
            && let Some(thread) = &self.selected
            && shared.cache.want_history(thread.as_str())
            && shared.cache.threads.contains_key(thread.as_str())
        {
            enqueue(
                &self.actions,
                &mut shared,
                Action::History(thread.clone(), None, false),
            );
            if shared.cache.want_history(thread.as_str()) {
                ui.ctx().request_repaint();
            }
        }
        let cut = self
            .selected
            .as_ref()
            .map_or(TranscriptCut::Live, |thread| shared.transcript_cut(thread));
        if matches!(cut, TranscriptCut::Live) {
            shared.previous_transcript = None;
        }
        if shared.connected && !syncing {
            // A tab drawn reads its run's history, so does each run the Subagents tab
            // stacks or has open, and so does one whose history a new session's projection
            // (a reconnect or resync) lacks. A window opened on many subagents asks a few
            // per frame and only while the client's queue is half empty, so it keeps room
            // for everything else.
            let mut reads = 0;
            let mut tabs = self.run_tabs.drawn(&self.dock);
            for peeked in self.side.peeked_docks() {
                tabs.extend(self.run_tabs.drawn(peeked));
            }
            let panes = self.subagents.wanted();
            let mut asked = std::collections::BTreeSet::new();
            for (thread, run) in tabs.into_iter().chain(panes) {
                if !asked.insert(run) {
                    continue;
                }
                if reads == RUN_READS_PER_FRAME
                    || self.actions.capacity() * 2 <= self.actions.max_capacity()
                {
                    ui.ctx().request_repaint();
                    break;
                }
                if shared.cache.want_run(run.as_str())
                    && let Some(generation) = shared.cache.run_generation(run.as_str())
                {
                    let action =
                        Action::History(thread.clone(), Some((run.clone(), generation)), false);
                    enqueue(&self.actions, &mut shared, action);
                    reads += 1;
                }
            }
            if let Some(thread) = &self.selected {
                if let TranscriptCut::Held(pull) = cut {
                    // The held rows can't drive near-top reads for the new cut.
                    if let Some(pull) = pull {
                        enqueue(&self.actions, &mut shared, pull.action());
                        ui.ctx().request_repaint(); // Retry next frame if the queue was full.
                    }
                } else {
                    if shared.cache.read_older_for_roots(thread.as_str()) {
                        let action = Action::History(thread.clone(), None, true);
                        enqueue(&self.actions, &mut shared, action);
                    }
                    // A branch shows its parent's rows through the branch point: the pages that
                    // hold them are read as the view needs them.
                    if let Some(pull) = transcript::branching::pull(&shared.cache, thread) {
                        enqueue(&self.actions, &mut shared, pull.action());
                    }
                }
            }
        }
        if shared.connected
            && shared
                .features
                .execution_mut()
                .is_some_and(|execution| execution.names_waiting())
        {
            ui.ctx().request_repaint();
        }
        if shared.features.focus_pending() {
            ui.ctx().request_repaint();
        }
        if let Some(web) = self.web.as_mut() {
            if compact_layout {
                web.follow_selection(
                    &selection_at_start,
                    &(self.project.clone(), self.selected.clone()),
                );
            }
            if let Some(out) = compact_out {
                if out.back {
                    let parent = web.route().parent(|thread| {
                        shared
                            .cache
                            .threads
                            .get(thread.as_str())
                            .map(|summary| summary.project.clone())
                    });
                    if let Some(parent) = parent {
                        web.go(parent);
                    }
                }
                if let Some(route) = out.go {
                    web.go(route);
                }
                if out.search {
                    self.thread_search.open(self.project.clone());
                }
                if out.back || out.search {
                    ui.ctx().request_repaint();
                }
            }
            if web.take_screen_changed() {
                ui.ctx().request_repaint();
            }
            web.show_sheet(ui.ctx());
            web_shell::dom::end_frame(ui.ctx());
            keep_web_panes_only(&mut self.dock, &mut self.side);
        }
    }
}

/// The project's name as the sidebar shows it: its latest listing, else the snapshot's,
/// else its id.
fn project_name(shared: &Shared, project: &ProjectId) -> String {
    let listed = match shared.features.workspace() {
        Some(workspace) => workspace.model().project_list(&shared.cache),
        None => shared.cache.projects.values().collect(),
    };
    listed
        .into_iter()
        .find(|summary| &summary.id == project)
        .map_or_else(
            || project.to_string(),
            |summary| summary.display_name.clone(),
        )
}

/// The tab an effect brings forward, then the tabs it opens beside when that tab is in no
/// dock; a folded column may hold either, and is unfolded before the dock is changed.
fn revealed_by(effect: &shell::Effect) -> Vec<shell::CoreTab> {
    use shell::CoreTab;
    let execution = CoreTab::Feature(features::FeatureId::Execution);
    match effect {
        shell::Effect::Open(tab @ (CoreTab::Plan | CoreTab::File(_))) => vec![*tab, execution],
        shell::Effect::Open(tab @ CoreTab::Diff) => vec![*tab, CoreTab::Notifications],
        shell::Effect::Open(CoreTab::Decisions) | shell::Effect::OpenDecision(_) => {
            vec![CoreTab::Decisions, execution]
        }
        shell::Effect::Open(tab) => vec![*tab],
        shell::Effect::OpenContext(_) => vec![CoreTab::Context],
        shell::Effect::Settings(features::settings::SettingsIntent::ChooseNormalProject) => {
            vec![CoreTab::Projects]
        }
        shell::Effect::Settings(features::settings::SettingsIntent::ConfigFile) => {
            vec![CoreTab::Feature(features::FeatureId::Settings)]
        }
        _ => Vec::new(),
    }
}

/// The message of a chat command a browser tab sends from the composer: its thread, words and
/// submission.
fn web_message(
    command: &workbench_protocol::commands::Command,
) -> Option<(ThreadId, String, String)> {
    use workbench_protocol::commands::Command;
    use workbench_protocol::namespaces::ConversationCommand;
    match command {
        Command::Conversation(
            ConversationCommand::SendChat(chat) | ConversationCommand::CreateExecution(chat),
        ) => Some((
            chat.thread.clone(),
            chat.text.clone(),
            chat.submission_id.to_string(),
        )),
        _ => None,
    }
}

/// Whether `effect` says something was drawn, which holds only for a pass that is shown. What
/// the person pressed, and the removal of a withdrawn message (which the core has settled), are
/// applied whatever becomes of the pass.
fn waits_for_shown_pass(effect: &shell::Effect) -> bool {
    matches!(
        effect,
        shell::Effect::Outbox(web_shell::outbox::Intent::Shown(_))
    )
}

/// What the person pressed on the bubble of a message.
fn apply_outbox(
    actions: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut Shared,
    intent: web_shell::outbox::Intent,
) {
    use connection::WebAction;
    use web_shell::outbox::Intent;
    match intent {
        Intent::Resend(id) => {
            let Some(request) = shared
                .web_outbox
                .entry(id)
                .and_then(|entry| entry.request.clone())
            else {
                return;
            };
            shared.web_outbox.resending(&request, true, None);
            enqueue(actions, shared, Action::Web(WebAction::Resend(request)));
        }
        Intent::Dismiss(id) | Intent::Shown(id) => {
            if let Some(entry) = shared.web_outbox.remove(id) {
                web_shell::outbox::forget(&entry);
            }
        }
        Intent::Restore(id) => {
            if let Some(entry) = shared.web_outbox.remove(id) {
                let draft = shared.drafts.entry(entry.thread.to_string()).or_default();
                if !draft.text.is_empty() {
                    draft.text.push('\n');
                }
                draft.text.push_str(&entry.text);
                draft.reattach.images = draft.reattach.images.saturating_add(entry.reattach.images);
                draft.reattach.files = draft.reattach.files.saturating_add(entry.reattach.files);
                draft.revision += 1;
                web_shell::drafts::edited(&entry.thread, &draft.text);
                web_shell::outbox::forget(&entry);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_effect(
    actions: &tokio::sync::mpsc::Sender<Action>,
    dock: &mut egui_dock::DockState<shell::CoreTab>,
    side: &mut side_panes::SidePanes,
    conversation: &mut conversation::ConversationPane,
    run_tabs: &mut run_tabs::RunTabs,
    subagents: &subagent_panes::SubagentPanes,
    shared: &mut Shared,
    effect: shell::Effect,
) {
    if let [tab, anchors @ ..] = revealed_by(&effect).as_slice() {
        side.reveal(dock, *tab);
        // A tab already in a dock is only brought forward; what it would open beside
        // stays folded.
        if dock.find_tab(tab).is_none() {
            for anchor in anchors {
                side.reveal(dock, *anchor);
            }
        }
    }
    {
        match effect {
            shell::Effect::Send(action) => {
                let context = match &*action {
                    Action::QuestionContext { group, .. } => Some((group.clone(), false)),
                    Action::OldQuestions { group, .. } => Some((group.clone(), true)),
                    _ => None,
                };
                // While the cut is replaced the read is left out on purpose, and the new cut
                // is asked anyway.
                let syncing = shared.syncing();
                if !enqueue(actions, shared, *action)
                    && !syncing
                    && let Some((group, old)) = context
                {
                    if old {
                        conversation.questions.old_questions_not_sent(&group);
                    } else {
                        conversation.questions.context_not_sent(&group);
                    }
                }
            }
            shell::Effect::ReadWebBodies(ids) => enqueue_web_bodies(actions, shared, ids),
            shell::Effect::OpenDecision(target) => {
                // A pane not drawn since the thread changed would take the first pass as the
                // change and drop the lane it was just asked for.
                conversation
                    .decisions
                    .follow_thread(shared.selected_thread.as_ref());
                conversation.decisions.jump(target);
                shell::focus(dock, shell::CoreTab::Decisions);
            }
            shell::Effect::Outbox(intent) => apply_outbox(actions, shared, intent),
            shell::Effect::SnapshotCandidate(_) | shell::Effect::ImageCandidate(_) => {}
            // Taken by the shell right after the conversation is drawn.
            shell::Effect::Inline(_) => {}
            shell::Effect::ShellOutput(key) => {
                let action = Action::ShellOutput {
                    projection: shared.projection,
                    request: transcript_shell_output::read_request(&key),
                };
                enqueue(actions, shared, action);
            }
            shell::Effect::ModelChoice(..) | shell::Effect::SandboxReview { .. }
                if shared.syncing() =>
            {
                // A choice for the thread waits for its detail, so it would be sent after the
                // replacement: refused here, before it is recorded as asked.
                shared.status = NOT_SENT_SYNCING.into();
            }
            shell::Effect::ModelChoice(thread, choice) => {
                if let Some(workspace) = shared.features.workspace_mut() {
                    workspace.ask(
                        thread.as_str(),
                        features::workspace::Intent::ModelChoice(choice),
                    );
                }
            }
            shell::Effect::SandboxReview {
                thread,
                value,
                seen,
            } => {
                if let Some(workspace) = shared.features.workspace_mut() {
                    workspace.ask(
                        thread.as_str(),
                        features::workspace::Intent::SandboxReview { value, seen },
                    );
                }
            }
            shell::Effect::RefreshSkills(project) => {
                if let Some(workspace) = shared.features.workspace_mut() {
                    workspace.refresh_skills(&project);
                }
            }
            shell::Effect::ModelLists(profiles) => {
                if let Some(settings) = shared.features.settings_mut() {
                    settings.want_model_capabilities(profiles);
                }
            }
            shell::Effect::Reveal(feature) => shared.features.reveal(feature),
            shell::Effect::DismissStopNotice => shared.stop_notice = None,
            shell::Effect::Open(shell::CoreTab::Plan) => shell::focus_beside(
                dock,
                shell::CoreTab::Plan,
                shell::CoreTab::Feature(features::FeatureId::Execution),
            ),
            // The tab opens beside the conversation, where the person pressed the header's button.
            shell::Effect::Open(shell::CoreTab::Context) => {
                shell::focus_beside(dock, shell::CoreTab::Context, shell::CoreTab::Conversation)
            }
            shell::Effect::OpenContext(target) => {
                if let Some(diagnostics) = shared.features.diagnostics_mut() {
                    diagnostics.open_context(&shared.cache, target);
                }
                shell::focus_beside(dock, shell::CoreTab::Context, shell::CoreTab::Conversation);
            }
            shell::Effect::Open(tab @ (shell::CoreTab::Diff | shell::CoreTab::Terminal)) => {
                shell::open_local(dock, tab);
            }
            shell::Effect::Open(shell::CoreTab::Discord) => {
                shell::focus_beside(dock, shell::CoreTab::Discord, shell::CoreTab::Notifications)
            }
            shell::Effect::Open(tab @ shell::CoreTab::File(_)) => shell::focus_beside(
                dock,
                tab,
                shell::CoreTab::Feature(features::FeatureId::Execution),
            ),
            shell::Effect::Open(tab) => shell::focus(dock, tab),
            // The frame's end reads the run's history once the tab is in the dock.
            shell::Effect::OpenRun(pane) => {
                let tab = shell::CoreTab::Run(run_tabs.open(pane));
                side.reveal(dock, tab);
                if dock.find_tab(&tab).is_none() {
                    side.reveal(
                        dock,
                        shell::CoreTab::Feature(features::FeatureId::Execution),
                    );
                }
                shell::focus_beside(
                    dock,
                    tab,
                    shell::CoreTab::Feature(features::FeatureId::Execution),
                );
            }
            shell::Effect::Goal(action) => {
                if let Some(execution) = shared.features.execution_mut() {
                    execution.enqueue_goal(action);
                }
            }
            shell::Effect::AskBtw {
                thread,
                operation,
                question,
            } => {
                if let Some(execution) = shared.features.execution_mut() {
                    execution.ask_btw(thread, operation, question);
                }
            }
            shell::Effect::Queue(intent) => {
                // Edit and Restore replace the composer from a read: not started on a cut
                // that is being replaced.
                if shared.syncing()
                    && matches!(intent, features::execution::queued_input::Intent::Start(_))
                {
                    shared.status = NOT_SENT_SYNCING.into();
                } else {
                    conversation::start_queue(shared, intent);
                }
            }
            shell::Effect::Reminder(intent) => {
                if let Some(workspace) = shared.features.workspace_mut() {
                    workspace.reminders.enqueue(intent);
                }
            }
            shell::Effect::Branch(request) => branches::start(actions, shared, request),
            // Taken out of the frame's effects where the selection is made.
            shell::Effect::Navigate(_) => {}
            shell::Effect::CloseBtw(thread) => {
                if let Some(execution) = shared.features.execution_mut() {
                    execution.close_btw(&thread);
                }
            }
            shell::Effect::Lane(action) => {
                if let Some(lanes) = shared.features.lanes_mut() {
                    lanes.enqueue_card(action);
                }
            }
            // Moving auto fix from another thread is confirmed in the Pull requests tab.
            shell::Effect::PullRequest(action) => {
                if shared
                    .features
                    .pull_requests_mut()
                    .is_some_and(|pull_requests| pull_requests.enqueue_bar(action))
                {
                    shared.features.reveal(features::FeatureId::PullRequests);
                }
            }
            shell::Effect::OpenArtifact(open) => shared.features.open_card_artifact(open),
            shell::Effect::OpenInView(open) => open_in_view(shared, open),
            // Taken before this, where the window's context is at hand.
            shell::Effect::OpenInDefaultApp(_) => {}
            shell::Effect::PullRequestChip(action) => {
                if let Some(pull_requests) = shared.features.pull_requests_mut() {
                    pull_requests.enqueue_chip(action);
                }
            }
            // The run tabs of other threads, out of the dock, go with the layout too.
            shell::Effect::ResetLayout => {
                *dock = shell::default_dock();
                side.reset();
                shell::place_decisions(dock, side);
                for run in run_tabs.clear() {
                    // The Subagents tab keeps the history of the runs it stacks.
                    if !subagents.holds(&run) {
                        shared.cache.forget_run(run.as_str());
                    }
                }
            }
            shell::Effect::ToggleSide(edge) => {
                if side.is_folded(edge) {
                    side.unfold(dock, edge, None);
                } else if let Err(why) = side.fold(dock, edge) {
                    shared.status = why.reason(edge);
                }
            }
            shell::Effect::Status(status) => shared.status = status,
            // The screen opens its own theme picker; nothing shared changes.
            shell::Effect::ThemeSettings => {}
            shell::Effect::CoreLifecycle => {
                #[cfg(not(target_arch = "wasm32"))]
                shared.clean_stop.open(clean_stop::Tab::Update);
            }
            // Model Settings is the settings feature's own overlay: no tab is created or selected.
            shell::Effect::Settings(features::settings::SettingsIntent::ChooseNormalProject) => {
                shell::focus(dock, shell::CoreTab::Projects);
            }
            shell::Effect::Settings(features::settings::SettingsIntent::ChooseSetupFailure(
                scope,
            )) => {
                if let Some(settings) = shared.features.settings_mut() {
                    settings.choose_setup_failure(scope);
                }
            }
            shell::Effect::ReportProblem => {
                if let Some(improvement) = shared.features.improvement_mut() {
                    improvement.open_report(None);
                }
            }
            shell::Effect::Settings(features::settings::SettingsIntent::SetupAssistant) => {
                if let Some(settings) = shared.features.settings_mut() {
                    settings.open_setup();
                }
            }
            shell::Effect::Settings(features::settings::SettingsIntent::ModelSettings(tab)) => {
                if let Some(settings) = shared.features.settings_mut() {
                    settings.open_modal(tab);
                }
            }
            shell::Effect::Settings(features::settings::SettingsIntent::Features) => {
                if let Some(settings) = shared.features.settings_mut() {
                    settings.open_features();
                }
            }
            shell::Effect::Settings(features::settings::SettingsIntent::ConfigFile) => {
                shell::focus(dock, shell::CoreTab::Feature(features::FeatureId::Settings));
            }
            shell::Effect::AttachRequested {
                request,
                project,
                thread,
            } => {
                *shared
                    .loading_attachments
                    .entry(thread.to_string())
                    .or_default() += 1;
                conversation
                    .attachment_imports
                    .insert(request, (project, thread));
            }
            shell::Effect::RetryAttachments { project, thread } => {
                let pending: Vec<_> = shared
                    .attachment_drafts
                    .get(thread.as_str())
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|file| file.reference.is_none() && !file.uploading && !file.uncertain)
                    .collect();
                for draft in pending {
                    enqueue(
                        actions,
                        shared,
                        Action::Upload {
                            project: project.clone(),
                            thread: thread.clone(),
                            file: draft.file,
                        },
                    );
                }
            }
            shell::Effect::RemoveAttachment { thread, id } => {
                if let Some(Some(upload)) = shared.remove_attachment_draft(thread.as_str(), &id) {
                    let command = Command::Conversation(ConversationCommand::DiscardAttachment {
                        attachment_id: upload,
                    });
                    enqueue(
                        actions,
                        shared,
                        Action::Command {
                            command,
                            draft: None,
                        },
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod shell_tests;

#[cfg(test)]
mod upload_regressions {
    use super::*;
    use workbench_protocol::namespaces::ExecutionCommand;

    fn upload() -> Action {
        Action::Upload {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t").unwrap(),
            file: crate::attachments::AttachmentFile {
                bytes: b"local bytes".to_vec(),
                ..crate::attachments::fixture_file()
            },
        }
    }
    fn send() -> Action {
        Action::Command {
            command: Command::Execution(ExecutionCommand::StopChat(StopChat::root_only(
                ThreadId::new("t").unwrap(),
                RunId::new("run-1").unwrap(),
            ))),
            draft: Some(("t".into(), 0)),
        }
    }
    #[test]
    fn attach_then_send_before_actor_runs_keeps_image_and_blocks_send() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut state = Shared::default();
        enqueue(&tx, &mut state, upload());
        assert!(
            state
                .attachment_drafts
                .get("t")
                .is_some_and(|i| i.len() == 1),
            "enqueue must register the image synchronously"
        );
        enqueue(&tx, &mut state, send());
        assert!(!state.sending.contains("t"));
        assert!(matches!(rx.try_recv(), Ok(Action::Upload { .. })));
        assert!(rx.try_recv().is_err(), "send must not overtake upload");
    }
    #[test]
    fn full_queue_keeps_local_image_for_explicit_retry() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(Action::Reconnect).ok().unwrap();
        let mut state = Shared::default();
        enqueue(&tx, &mut state, upload());
        assert_eq!(state.attachment_drafts["t"][0].file.bytes, b"local bytes");
        assert!(state.attachment_drafts["t"][0].reference.is_none());
    }
    #[tokio::test]
    async fn discard_while_upload_reply_is_held_keeps_draft() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut state = Shared::default();
        enqueue(&tx, &mut state, upload());
        let Action::Upload { .. } = rx.recv().await.unwrap() else {
            panic!()
        };
        let (release, held) = tokio::sync::oneshot::channel();
        let reply = tokio::spawn(async move {
            held.await.unwrap();
        });
        assert!(
            state.take_attachment_drafts("t").is_none(),
            "discard must be refused until upload has a known outcome"
        );
        release.send(()).unwrap();
        reply.await.unwrap();
        assert_eq!(state.attachment_drafts["t"].len(), 1);
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;

    fn ids() -> (ProjectId, ThreadId) {
        (ProjectId::new("p").unwrap(), ThreadId::new("t").unwrap())
    }

    #[test]
    fn navigation_changes_the_selection_like_the_built_in_selector() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut shared = Shared {
            connected: true,
            ..Default::default()
        };
        let (id, thread) = ids();
        let (mut project, mut selected) = (None, None);
        let frame = |navigation| FeatureFrame {
            lane_pages: Vec::new(),
            data: Vec::new(),
            html: Vec::new(),
            previews: Vec::new(),
            images: Vec::new(),
            cards: Vec::new(),
            observations: Vec::new(),
            lanes: Vec::new(),
            pull_requests: Vec::new(),
            open_discord_pane: false,
            open_decision: None,
            open_plan: false,
            open_conversation: false,
            report_problem: Vec::new(),
            settings: Vec::new(),
            actions: vec![],
            navigation: vec![navigation],
        };

        apply_frame(
            &tx,
            &mut shared,
            &mut project,
            &mut selected,
            frame(Navigation::SelectThread {
                project: id.clone(),
                thread: thread.clone(),
            }),
        );
        assert_eq!(
            (project.as_ref(), selected.as_ref()),
            (Some(&id), Some(&thread))
        );
        // Selecting a thread loads its history, as the built-in selector does.
        assert!(matches!(rx.try_recv(), Ok(Action::History(t, None, false)) if t == thread));

        apply_frame(
            &tx,
            &mut shared,
            &mut project,
            &mut selected,
            frame(Navigation::SelectProject(id.clone())),
        );
        assert_eq!((project.as_ref(), selected.as_ref()), (Some(&id), None));

        apply_frame(
            &tx,
            &mut shared,
            &mut project,
            &mut selected,
            frame(Navigation::NewConversation(id.clone())),
        );
        assert_eq!(project.as_ref(), Some(&id));
        assert!(selected.is_some() && selected != Some(thread));
        assert!(
            rx.try_recv().is_err(),
            "only selecting a thread sends anything"
        );
    }

    // Given: a run tab wants run-a, and the client queue is full
    // When: run-a's first page is enqueued
    // Then: run-a is not kept as asked for, so the next frame asks again
    #[test]
    fn a_run_history_the_queue_refuses_is_asked_for_again() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut shared = Shared {
            connected: true,
            ..Default::default()
        };
        let (_, thread) = ids();
        enqueue(
            &tx,
            &mut shared,
            Action::History(thread.clone(), None, false),
        );
        assert!(shared.cache.want_run("run-a"));
        let run = RunId::new("run-a").unwrap();
        let generation = shared.cache.run_generation("run-a").unwrap();
        enqueue(
            &tx,
            &mut shared,
            Action::History(thread, Some((run, generation)), false),
        );
        assert!(shared.cache.want_run("run-a"));
    }

    // Given: run-a's tab shows a page whose older read failed, and the client queue is full
    // When: Retry reads run-a again from its newest page and the queue refuses it
    // Then: the pages shown are kept and the older read can be retried again
    #[test]
    fn a_read_again_the_queue_refuses_keeps_the_run_pages_and_the_retry() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut shared = Shared {
            connected: true,
            ..Default::default()
        };
        let (_, thread) = ids();
        enqueue(
            &tx,
            &mut shared,
            Action::History(thread.clone(), None, false),
        );
        assert!(shared.cache.want_run("run-a"));
        let page = workbench_protocol::views::Page::<workbench_protocol::views::CommittedMessage> {
            items: Vec::new(),
            next_cursor: Some(workbench_protocol::ids::PageCursor::new("stale").unwrap()),
            snapshot_revision: workbench_protocol::wire::Revision(1),
        };
        shared.cache.run_history_page("run-a", page, false);
        shared.cache.older_asked("run-a");
        shared.cache.older_failed("run-a");
        let run = RunId::new("run-a").unwrap();
        let generation = shared.cache.run_generation("run-a").unwrap();
        enqueue(
            &tx,
            &mut shared,
            Action::History(thread, Some((run, generation)), false),
        );
        assert!(!shared.cache.want_run("run-a"), "the run is still kept");
        assert!(shared.cache.older_read_failed("run-a"));
        assert!(!shared.cache.older_loading("run-a"));
    }
}

#[cfg(test)]
mod keymap_tests {
    use egui::{Key, Modifiers};

    use super::*;

    fn action(keymap: &crate::keymap::Keymap, key: Key, modifiers: Modifiers) -> Option<KeyAction> {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let mut action = None;
        let mut output = ctx.run_ui(raw, |ui| {
            action = ui.input(|input| keymap.action_for_input(input));
        });
        output.textures_delta.clear();
        action
    }

    // Given: a ui.toml binding SaveLayout to Alt+S and the role switch to Alt+R
    // When: the core client's keymap is built from it
    // Then: Alt+S saves; Alt+R is no action and stays with a focused terminal
    #[test]
    fn the_keymap_follows_ui_settings_without_the_role_switch() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ui.toml"),
            "[keybinds.bindings]\nsave_layout = \"Alt+S\"\ncycle_agent_role = \"Alt+R\"\n",
        )
        .unwrap();

        let keymap = core_keymap(&ui_settings(dir.path()).keybinds);

        assert_eq!(
            action(&keymap, Key::S, Modifiers::ALT),
            Some(KeyAction::SaveLayout)
        );
        assert_eq!(action(&keymap, Key::R, Modifiers::ALT), None);
        assert!(!keymap.passes_through_terminal(Key::R, Modifiers::ALT));
    }

    // Given: a ui.toml that does not parse
    // When: the settings are read
    // Then: the defaults are used
    #[test]
    fn unreadable_ui_settings_give_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ui.toml"), "version = \"x\"").unwrap();

        assert_eq!(
            ui_settings(dir.path()),
            crate::ui_settings::UiSettings::default()
        );
    }
}

#[cfg(test)]
mod client_config_tests {
    // The core accepts an update Prepare only from a connection that declared the desktop
    // surface itself; an omitted declaration is refused there.
    #[test]
    fn the_product_gui_declares_the_desktop_surface() {
        assert_eq!(
            super::client_config().local_surface,
            Some(workbench_protocol::handshake::LocalSurface::Desktop)
        );
    }
}
