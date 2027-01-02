//! The conversation tab of the core client, laid out as the embedded workbench's
//! conversation pane: a header, the committed transcript, the cards that wait for the
//! person, and the composer at the bottom. It draws only what the core has committed.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use web_time::Instant;

use crate::theme::tokens::ThreadRunPhase;
use egui::{RichText, Ui};
use workbench_protocol::namespaces::diagnostics::ThreadUsage;
use workbench_protocol::namespaces::execution::{GoalPhase, GoalView};
use workbench_protocol::namespaces::{ApprovalsCommand, ConversationCommand, ExecutionCommand};
use workbench_protocol::wire::InstanceEpoch;
use workbench_protocol::{commands::*, ids::*, views::*};

use super::branches::{BranchView, Branching};
use super::cache::{Cache, ReceiptRead};
use super::click_ops;
use super::connection::Action;
use super::features::diagnostics::metrics::{
    THREAD_WALL_HINT, TTFT_HINT, WALL_REPAINT, cache_hint, cache_notice, cache_text,
    context_metric, rate_value, tps_tooltip, tps_value, ttft_text, wall_text,
};
use super::features::diagnostics::{ContextTarget, WallSample, cost_hint, cost_text, total_cost};
use super::features::execution::queued_input::QueueView;
use super::features::execution::{BtwCardView, ExecutionBand};
use super::features::lanes::{
    CardChoice, CardPlace, LaneCardAction, LaneCardView, LaneRefs, lane_body,
};
use super::features::pull_requests::{PullRequestBar, PullRequestChips};
use super::features::workspace::{ProjectSkills, RunState, run_state_of};
use super::features::{FeatureId, Navigation, Selection};
use super::find::{Change, Target};
use super::questions;
use super::ref_chips::CardCandidate;
use super::run_tabs::RunTab;
use super::shell::{CoreTab, Effect};
use super::transcript::{self, Scope, TranscriptView};
use super::web_shell::outbox;
use super::{ClientAttachmentDraft, Draft};
use crate::attachments::{AttachmentIo, Intake};
use crate::composer_input::CompletionState;
use crate::panes::goal_widgets::{
    GoalBandView, GoalCheckRow, GoalPhaseView, GoalPress, progress_band,
};
use crate::panes::phase_indicator::phase_circle;
use crate::panes::pull_request_widgets;
use crate::panes::tab_attention::run_phase;
use crate::panes::transcript_widgets::{
    event_line, full_input, request_card, run_transcript_empty, run_transcript_header,
};
use crate::theme::icons;
use crate::theme::text::{h3, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{
    accessible, empty_state, fill_label, ghost, hidden_text, icon_button, icon_text, labeled,
    metric_detailed, pane_root, pending_button, soft_frame,
};

mod body_place;
mod btw;
pub(super) mod compact_lane;
mod composer;
mod discord_approval;
mod eval_approval;
pub(super) mod layout_probe;
mod mentions;
mod new_chat;
mod primary_action;
mod queue;
mod review;
mod send_notice;
mod skills;
mod slash;

pub(super) use composer::hold_web_composer;
pub use queue::Reattach;
pub(super) use queue::{selected as queue_selected, settle as settle_queue, start as start_queue};

/// The skills of the project the composer is drawn for, as the workspace feature holds them.
#[derive(Debug, Default)]
struct SkillsKnown {
    project: Option<ProjectId>,
    state: Option<ProjectSkills>,
    fetching: bool,
    /// A mention started in the composer: the list is to be asked for again.
    refresh_wanted: bool,
}

pub struct ConversationPane {
    model_picker: crate::panes::core_model_picker::CoreModelPicker,
    model_catalog: Option<workbench_protocol::namespaces::settings::ProjectModelChoices>,
    /// What the saved providers' model lists say, for the picker's labels and options.
    model_details: crate::panes::core_model_picker::ModelDetails,
    model_choice: workbench_protocol::commands::ModelChoice,
    model_thread: Option<ThreadId>,
    model_saving: bool,
    /// The unsettled press of the model picker, or why the last one did nothing.
    model_press: super::features::workspace::PressView,
    draft_model_choices: BTreeMap<String, workbench_protocol::commands::ModelChoice>,
    /// What the selected conversation's sandbox review looks like to the core, as of the last frame.
    review: review::ReviewView,
    /// The sandbox review chosen on each new conversation's screen, until its first message.
    draft_reviews: BTreeMap<String, review::DraftReview>,
    /// The conversation whose sandbox review dialog is open.
    review_dialog: Option<ThreadId>,
    /// The new conversation whose first message waits for the project's sandbox review default.
    review_send_waiting: Option<review::WaitingSend>,
    /// The desktop's send between the pass that took it and the pass that queues it.
    pub(super) held: Option<HeldSend>,
    /// The question groups shown here and in Decisions: drafts, the question in front of
    /// each group and what was sent.
    pub(super) questions: super::questions::QuestionsState,
    /// What Decisions keeps of its own view.
    pub(super) decisions: super::decisions::DecisionsState,
    pub(super) attachment_io: AttachmentIo,
    pub(super) attachment_imports: BTreeMap<String, (ProjectId, ThreadId)>,
    composer_role: ComposerRole,
    completion: CompletionState,
    /// The thread the composer was last drawn for: Esc's dismissal does not carry
    /// over to another thread, as the embedded workbench clears it on a switch.
    completion_thread: Option<ThreadId>,
    /// The draft owned by the page's composer, not necessarily the current route.
    web_composer_thread: Option<ThreadId>,
    /// Whether the composer held focus at the end of the last frame it was drawn in.
    was_focused: bool,
    mentions: mentions::MentionWork,
    /// What the core listed as the selected project's skills, as of the last frame.
    skills: SkillsKnown,
    /// Pasted and dropped files, captured before the frame, for the attachment worker.
    intakes: Vec<(ProjectId, ThreadId, Intake)>,
    /// What the slash commands answered, per thread: shown at the transcript's end
    /// until the thread's next submission. Kept on this machine only.
    notices: BTreeMap<String, Vec<String>>,
    navigation: Option<Navigation>,
    /// The message bodies asked of the projection numbered `projection`.
    requested_bodies: BTreeSet<String>,
    /// The approvals of the projection numbered `projection` whose whole input was asked
    /// for without the Show full input button; each is asked once, and a failed read
    /// leaves the button.
    approval_reads: BTreeSet<String>,
    projection: u64,
    /// The selected thread's side question is still being answered, as of the last frame.
    btw_asking: bool,
    /// Ctrl+F: the bar that searches the transcript of the thread or run tab it was opened in.
    pub(super) find: super::find::Find,
}

impl Default for ConversationPane {
    fn default() -> Self {
        Self {
            model_picker: Default::default(),
            model_catalog: None,
            model_details: Default::default(),
            model_choice: Default::default(),
            model_thread: None,
            model_saving: false,
            model_press: Default::default(),
            draft_model_choices: Default::default(),
            review: Default::default(),
            draft_reviews: Default::default(),
            review_dialog: None,
            review_send_waiting: None,
            held: None,
            questions: Default::default(),
            decisions: Default::default(),
            attachment_io: AttachmentIo::default(),
            attachment_imports: BTreeMap::new(),
            composer_role: ComposerRole::Worker,
            completion: CompletionState::default(),
            completion_thread: None,
            web_composer_thread: None,
            was_focused: false,
            mentions: mentions::MentionWork::default(),
            skills: SkillsKnown::default(),
            intakes: Vec::new(),
            notices: BTreeMap::new(),
            navigation: None,
            requested_bodies: BTreeSet::new(),
            approval_reads: BTreeSet::new(),
            projection: 0,
            btw_asking: false,
            find: super::find::Find::default(),
        }
    }
}

impl ConversationPane {
    /// Before the dock is drawn: Ctrl+F opens the find bar for `open_for` (see
    /// [`super::find::Find::begin_frame`]), and Esc closes it with the cursor back in the
    /// composer of a thread.
    pub(super) fn find_begin_frame(
        &mut self,
        ctx: &egui::Context,
        open_for: Option<super::find::Target>,
    ) -> super::find::Change {
        let change = self.find.begin_frame(ctx, open_for);
        if matches!(change, super::find::Change::Closed(Target::Thread(_))) {
            self.request_composer_focus();
        }
        change
    }

    /// What the core said of the selected conversation's sandbox review. A conversation the core
    /// has takes the place of its screen's draft.
    pub(super) fn sync_review(
        &mut self,
        detail: Option<&workbench_protocol::namespaces::workspace::ThreadDetail>,
        pending: bool,
        default: Option<Option<workbench_protocol::namespaces::settings::SandboxEscalationFeature>>,
    ) {
        self.review = review::ReviewView {
            thread: detail.map(|detail| detail.sandbox_review),
            pending,
            default,
        };
        if let Some(detail) = detail {
            self.draft_reviews.remove(detail.thread.as_str());
        }
    }

    pub(super) fn sync_model_picker(
        &mut self,
        thread: Option<&ThreadId>,
        catalog: Option<&workbench_protocol::namespaces::settings::ProjectModelChoices>,
        details: crate::panes::core_model_picker::ModelDetails,
        detail: Option<&workbench_protocol::namespaces::workspace::ThreadDetail>,
        (saving, press): (bool, super::features::workspace::PressView),
    ) {
        if self.model_thread.as_ref() != thread {
            self.model_picker.close();
        }
        self.model_thread = thread.cloned();
        self.model_catalog = catalog.cloned();
        self.model_details = details;
        self.model_saving = saving;
        self.model_press = press;
        self.model_choice = detail
            .map(|d| d.model_choice.clone())
            .or_else(|| thread.and_then(|t| self.draft_model_choices.get(t.as_str()).cloned()))
            .unwrap_or_default();
        if let Some(detail) = detail {
            self.draft_model_choices.remove(detail.thread.as_str());
        }
    }

    /// Follows the skills the core listed for the selected project, for the `@`
    /// completion and for the skills a message names.
    pub(super) fn sync_skills(
        &mut self,
        project: Option<&ProjectId>,
        state: Option<&ProjectSkills>,
        fetching: bool,
    ) {
        if self.skills.project.as_ref() != project {
            self.skills.project = project.cloned();
        }
        if self.skills.state.as_ref() != state {
            self.skills.state = state.cloned();
        }
        self.skills.fetching = fetching;
        self.mentions.set_skills(match &self.skills.state {
            Some(ProjectSkills::Ready(skills)) => Some(skills),
            _ => None,
        });
    }

    /// A new projection (a reconnect or resync) holds none of the bodies or approval inputs
    /// read before, so its messages and approvals ask for them again.
    pub(super) fn follow_projection(&mut self, projection: u64) {
        if self.projection != projection {
            self.projection = projection;
            self.questions.follow_projection(projection);
            self.requested_bodies.clear();
            self.approval_reads.clear();
        }
    }

    /// The bodies already asked of this projection, which the last lines of a pane's run
    /// ask through as the transcript does: one read per body whoever shows it.
    pub(super) fn requested_bodies(&mut self) -> &mut BTreeSet<String> {
        &mut self.requested_bodies
    }
}

/// A desktop message between the pass that took it from the composer and the next one, which
/// queues it: the actor cannot answer it before the pass that draws its bubble, because it is
/// queued only while that pass holds the shared lock.
pub(super) struct HeldSend {
    pub(super) thread: ThreadId,
    pub(super) text: String,
    pub(super) submission: String,
    pub(super) reattach: Reattach,
    pub(super) action: Action,
    pub(super) capture: Capture,
}

/// What a held send was made against. A send whose context changed is not sent.
pub(super) struct Capture {
    pub(super) projection: u64,
    pub(super) epoch: Option<InstanceEpoch>,
    /// The cut was being replaced when it was made.
    pub(super) syncing: bool,
    /// The draft's revision once the message was taken out of it.
    pub(super) revision: u64,
    /// The attachment IDs of the command.
    pub(super) files: Vec<AttachmentId>,
}

impl HeldSend {
    /// Moves the message out of `draft`, once: its words and its reattach note now belong to the
    /// held send, and the composer is empty. `context` is the projection, the core epoch and
    /// whether the cut is being replaced.
    pub(super) fn take(
        draft: &mut Draft,
        thread: ThreadId,
        submission: String,
        action: Action,
        (projection, epoch, syncing): (u64, Option<InstanceEpoch>, bool),
        files: Vec<AttachmentId>,
    ) -> Self {
        let text = std::mem::take(&mut draft.text);
        let reattach = std::mem::take(&mut draft.reattach);
        draft.clear();
        Self {
            thread,
            text,
            submission,
            reattach,
            action,
            capture: Capture {
                projection,
                epoch,
                syncing,
                revision: draft.revision,
                files,
            },
        }
    }
}

/// A composer that is locked: the words it shows meanwhile, and the submission they are found by
/// among what the screen draws (`None` while the message is held).
pub(in crate::core_client) struct Locked<'a> {
    pub text: &'a str,
    pub submission: Option<&'a str>,
}

/// The one judgment of whether the composer of `thread` is locked: a message of it is held for
/// the next pass, or is being put to the core. No state of its own is kept for it, so the lock
/// ends with the send, whatever it comes to.
pub(in crate::core_client) fn locked_text<'a>(
    held: Option<&'a HeldSend>,
    outbox: &'a super::web_shell::outbox::Outbox,
    thread: &ThreadId,
) -> Option<Locked<'a>> {
    if let Some(held) = held.filter(|held| held.thread == *thread) {
        return Some(Locked {
            text: &held.text,
            submission: None,
        });
    }
    outbox.sending(thread).map(|entry| Locked {
        text: &entry.text,
        submission: entry.submission.as_deref(),
    })
}

/// The IDs of the files of `thread` that are ready to be sent with a message.
pub(super) fn ready_files(
    attachment_drafts: &BTreeMap<String, Vec<ClientAttachmentDraft>>,
    thread: &str,
) -> Vec<AttachmentId> {
    attachment_drafts
        .get(thread)
        .into_iter()
        .flatten()
        .filter_map(|file| {
            file.reference
                .as_ref()
                .map(|reference| reference.id.clone())
        })
        .collect()
}

pub struct ConversationIo<'a> {
    pub cache: &'a Cache,
    pub held_transcript: Option<&'a Cache>,
    pub connected: bool,
    pub(super) escalation: super::features::settings::EscalationView,
    pub drafts: &'a mut BTreeMap<String, Draft>,
    pub attachment_drafts: &'a BTreeMap<String, Vec<ClientAttachmentDraft>>,
    /// The conversations opened and not yet sent, by project: the selected thread is
    /// shown as the new-conversation screen only when it is the project's entry here.
    pub new_conversations: &'a BTreeMap<ProjectId, ThreadId>,
    /// The new conversations the core accepted and has not listed yet (see [`Presence`]).
    pub awaiting_threads: &'a BTreeMap<String, ProjectId>,
    /// The selected project's name, for the new-conversation screen's heading.
    pub project_name: &'a str,
    pub sending: &'a BTreeSet<String>,
    pub loading_attachments: &'a BTreeMap<String, usize>,
    /// What relative links in the transcripts resolve against: the selected
    /// thread's working tree on this machine.
    pub link_base: Option<&'a Path>,
    /// The model last reported for the selected thread's current root.
    pub root_model: Option<&'a str>,
    /// What the ledger holds for the selected thread, once the core answered.
    pub thread_usage: Option<&'a ThreadUsage>,
    /// The wall time of the selected thread, once the core answered for it, and the moment it
    /// is shown at.
    pub(crate) thread_wall: Option<WallSample>,
    pub(crate) now: Instant,
    /// The branches being created from the selected project's conversations.
    pub branching: &'a Branching,
    /// What the Web shows of the messages it sent and the core has not taken in yet.
    pub web_outbox: &'a super::web_shell::outbox::Outbox,
    /// The projection and the core epoch this frame is drawn from (see [`Capture`]).
    pub projection: u64,
    pub epoch: Option<InstanceEpoch>,
    /// What the latest settled Continue or message of each thread came to (see `Shared`).
    pub continue_outcomes: &'a BTreeMap<String, (u64, Option<String>)>,
    /// The cut on screen is being replaced: the transcript asks for nothing (no body, no
    /// approval input, no context), and a conversation not read yet is still loading.
    pub syncing: bool,
    /// The replacement has lasted long enough to be shown: the controls that change state
    /// are drawn disabled.
    pub sync_shown: bool,
    /// The moment this frame is judged at, for the deadline of a bubble.
    pub(crate) frame_at: web_time::Instant,
}

/// Where the core is with a thread: it accepts a first message before it lists the thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    New,
    Accepted,
    Listed,
}

impl ConversationIo<'_> {
    fn presence(&self, thread: &str) -> Presence {
        if self.cache.threads.contains_key(thread) {
            Presence::Listed
        } else if self.awaiting_threads.contains_key(thread) {
            Presence::Accepted
        } else {
            Presence::New
        }
    }

    fn can_send(&self, thread: &str) -> bool {
        super::can_send(
            self.sending,
            self.loading_attachments,
            self.attachment_drafts,
            thread,
        )
    }
}

/// What the areas draw into the conversation: the execution feature's goal and plan band
/// above the composer, the lanes feature's card of a lane thread under the header, and the
/// pull requests feature's chips and drawer, which live in that same band. Each is drawn only
/// for the thread it was read for.
pub struct Bands<'a> {
    pub band: Option<ExecutionBand<'a>>,
    pub lane: Option<(&'a ThreadId, LaneCardView<'a>)>,
    pub pull_request: Option<PullRequestBar<'a>>,
    /// The open suggestions of the thread's pull requests, offered on the tool cards.
    pub chips: Option<PullRequestChips<'a>>,
    /// The selected thread's side question, drawn directly above the composer.
    pub btw: Option<BtwCardView<'a>>,
    /// The Edit or Restore of a queued input in progress, and why the last one ended.
    pub queue: QueueView,
    /// What the footers of completed turns need to branch the conversation.
    pub branch: Option<BranchView<'a>>,
    pub(super) reminders: Option<&'a super::reminders::Model>,
    /// The live page of the window, and whether a card of this conversation may become it.
    pub inline: Option<super::inline_live::InlineHost<'a>>,
}

/// `root` is the thread's current root run, as its detail names it.
pub fn show(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    io: &mut ConversationIo<'_>,
    selection: &Selection,
    Bands {
        band,
        lane,
        pull_request,
        chips,
        btw,
        queue,
        branch,
        reminders,
        inline,
    }: Bands<'_>,
    root: Option<&RunId>,
    effects: &mut Vec<Effect>,
) {
    pane.submit_intakes(ui.ctx(), (io.sending, io.syncing), effects);
    pane_root(ui, "Conversation", |ui| {
        let (Some(project), Some(thread)) = (selection.project.clone(), selection.thread.clone())
        else {
            empty_state(
                ui,
                "No conversation selected",
                "Pick or start a thread in Projects",
                None,
            );
            return;
        };
        if !io.connected {
            ui.colored_label(
                palette().WARNING_FG,
                "Not connected to the core. Nothing runs in this window in its place.",
            );
        }
        if io.new_conversations.get(&project) == Some(&thread) {
            ui.add_enabled_ui(io.connected, |ui| {
                new_chat::new_chat(ui, pane, io, &project, &thread, effects);
            });
            return;
        }
        let activity = activity(io.cache, &thread, root);
        let stop = stop_chat(io.cache, &thread, root);
        pane.btw_asking = btw.as_ref().is_some_and(BtwCardView::asking);
        ui.add_enabled_ui(io.connected, |ui| {
            let compact = super::web_shell::compact(ui.ctx());
            let lane = lane.filter(|(lane_thread, _)| *lane_thread == &thread);
            let compact_lane = compact_lane::enabled(ui, io.cache, &thread);
            let disclosure_id = egui::Id::unique(("compact-lane", thread.as_str()));
            let mut open = if compact_lane {
                compact_lane::Open::load(ui, disclosure_id)
            } else {
                compact_lane::Open::default()
            };
            pane.find.leave_other_thread(&thread);
            let show_header = |ui: &mut Ui,
                               pane: &mut ConversationPane,
                               io: &ConversationIo<'_>,
                               effects: &mut Vec<Effect>| {
                header(ui, io, &thread, root, activity, stop.as_ref(), effects);
                if super::web_shell::is_web(ui.ctx())
                    && let Some(lead) = io
                        .cache
                        .threads
                        .get(thread.as_str())
                        .filter(|summary| summary.lane)
                        .and_then(|summary| summary.lead_thread.as_ref())
                    && ui.link("Open lead conversation").clicked()
                {
                    effects.push(Effect::Navigate(Navigation::SelectThread {
                        project: io
                            .cache
                            .threads
                            .get(lead.as_str())
                            .map_or_else(|| project.clone(), |summary| summary.project.clone()),
                        thread: lead.clone(),
                    }));
                }
                if let Some((_, card)) = lane.as_ref() {
                    let refused = continue_refusal(io, card.lead);
                    lane_card(ui, io.cache, card, pane.composer_role, refused, effects);
                }
            };
            let find_target = Target::Thread(thread.clone());
            let show_find = |ui: &mut Ui, pane: &mut ConversationPane| {
                if matches!(pane.find.bar(ui, &find_target), Change::Closed(_)) {
                    pane.request_composer_focus();
                    if compact {
                        // This bar is drawn after the composer on the Web.
                        ui.ctx().request_repaint();
                    }
                }
            };
            if !compact {
                show_header(ui, pane, io, effects);
                show_find(ui, pane);
            }
            let conversation_height = ui.available_height();
            let details_max = conversation_height * 0.3;
            // Where the words of each accepted message are drawn, once for this pass.
            let places = outbox::accepted_places(io.web_outbox, &thread, |submission| {
                body_place::place(io, &thread, submission)
            });
            // The panels are declared bottom first: the composer takes its height before the band,
            // the band before the questions notice and the questions, so that on screen the questions
            // sit above the plan. A window too short for all of them squeezes the questions and the
            // band, never the composer.
            let questions = questions::open_groups(io.cache, &thread);
            let compact_composer = compact.then(|| {
                // Give questions a touch-height viewport when there is room for it after the
                // composer. A very short viewport still prioritizes typing and sending.
                let question_room = if questions.is_empty() {
                    0.0
                } else {
                    (conversation_height - COMPOSER_MIN_HEIGHT - TOUCH_TARGET).clamp(0.0, TOUCH_TARGET)
                };
                composer::CompactSpace {
                    height: (conversation_height - SP_1).max(0.0),
                    preferred_question_room: question_room,
                    lane: compact_lane,
                    find_room: if pane.find.is_open_for(&find_target) {
                        super::find::BAR_HEIGHT
                    } else {
                        0.0
                    },
                }
            });
            let composer_id = ui.scope_id().with("composer");
            let flush = |top: i8, bottom: i8| {
                egui::Frame::NONE.inner_margin(egui::Margin {
                    left: 0,
                    right: 0,
                    top,
                    bottom,
                })
            };
            let panel = egui::Panel::bottom(composer_id)
                .resizable(false)
                .show_separator_line(false)
                .frame(flush(0, SP_1 as i8));
            let mut lane_summary_shown = false;
            let mut lane_question_row = false;
            let mut composer_and_status = |ui: &mut Ui| {
                    // The band, or the questions when there is none, sits flush on the
                    // composer, as in the embedded workbench.
                    let vertical_spacing = ui.spacing().item_spacing.y;
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let room = composer::composer(
                        ui,
                        pane,
                        io,
                        &project,
                        &thread,
                        composer::ComposerOptions {
                            activity,
                            reminders,
                            stop: stop.as_ref(),
                            compact_space: compact_composer,
                        },
                        effects,
                    );
                    lane_summary_shown = room.as_ref().is_some_and(|room| room.lane_summary);
                    lane_question_row = room.as_ref().is_some_and(|room| room.lane_question_row);
                    ui.spacing_mut().item_spacing.y = vertical_spacing;
                    let show_status = |ui: &mut Ui| {
                        status_strip(
                            ui,
                            io.cache,
                            &thread,
                            root,
                            activity,
                            StatusUsage {
                                usage: io.thread_usage,
                                wall: io.thread_wall,
                                now: io.now,
                            },
                        );
                    };
                    if compact_lane {
                        compact_lane::status(
                            ui, io.cache, &thread, root, activity,
                            StatusUsage { usage: io.thread_usage, wall: io.thread_wall, now: io.now },
                            (room.map_or(0.0, |room| room.status), &mut open.status),
                        );
                    } else if let Some(composer::CompactRoom { status: room, .. }) = room {
                        if room >= ui.text_style_height(&egui::TextStyle::Small) {
                            // With wrapping, a single-line height check is not sufficient.
                            // An unallocated, invisible child measures the actual rows.
                            let mut measure = ui.new_child(egui::UiBuilder::new()
                                .id_salt("status-size").invisible());
                            show_status(&mut measure);
                            if measure.min_size().y <= room {
                                show_status(ui);
                            }
                        }
                    } else {
                        show_status(ui);
                    }
                };
            let composer_panel = panel.show(ui, |ui| {
                if let Some(space) = compact_composer {
                    // Keep the panel's measured rect within its budget, even if the
                    // editor itself extends below the screen. Otherwise an overflowing
                    // bottom panel moves its reported top down into the composer.
                    let top = ui.cursor().top();
                    let allocated = ui.max_rect().height();
                    let mut child = ui.new_child(egui::UiBuilder::new().id_salt("compact-composer"));
                    composer_and_status(&mut child);
                    let mut used = child.min_rect();
                    let natural_height = used.height();
                    used.max.y = used.max.y.min(top + space.height);
                    if compact_lane {
                        let key = composer_id.with("compact-lane-panel-height");
                        let changed = ui.data_mut(|data| {
                            let prior = data.get_temp::<f32>(key);
                            data.insert_temp(key, natural_height);
                            prior.is_none_or(|prior| (prior - natural_height).abs() > 0.5)
                        });
                        // Recovering from an extremely short viewport can release
                        // the previous cap without changing the intrinsic height.
                        if changed || (used.height() - allocated).abs() > 0.5 {
                            redraw_compact_lane(ui, "lane composer and status height changed");
                        }
                    }
                    ui.advance_cursor_after_rect(used);
                } else {
                    composer_and_status(ui);
                }
            });
            layout_probe::reset(ui.ctx());
            layout_probe::record(ui.ctx(), layout_probe::Slot::Composer, composer_panel.response.rect);
            // Even if none of the remaining space is visible, lay out Find and the
            // question dock. The DOM and edit sheet need to see the same fields on
            // consecutive passes; clipping them must not change their identity.
            if compact {
                // A focused find field must not scroll off with the informational header.
                if pane.find.is_open_for(&find_target) {
                    let room = ui.available_height().clamp(0.0, super::find::BAR_HEIGHT);
                    egui::Panel::top(composer_id.with("find"))
                        .exact_size(room)
                        .show_separator_line(false)
                        .frame(flush(0, 0))
                        .show(ui, |ui| show_find(ui, pane));
                }
                // Dock the composer before laying out the header: a wrapped lane report
                // must not push the input below the viewport when the keyboard opens.
                // Give the header at most half of what remains, leaving the questions their
                // least share of the conversation (and at least a finger's height).
                if lane_summary_shown {
                    if ui.available_height() < TOUCH_TARGET {
                        redraw_compact_lane(ui, "lane summary is waiting for the composer panel");
                    } else {
                        let phase = thread_phase(io.cache, &thread, root, activity);
                        let stalled = io.cache.threads.get(thread.as_str())
                            .is_some_and(|view| view.lane_delivery_scan_stalled);
                        compact_lane::lane_summary(
                            ui,
                            lane.as_ref().map(|(_, card)| card),
                            phase,
                            stalled,
                            &mut open.header,
                        );
                    }
                }
                let remaining = ui.available_height();
                let header_room = if questions.is_empty() {
                    remaining * 0.5
                } else {
                    let least = (conversation_height * questions::card::DOCK_MIN).max(TOUCH_TARGET);
                    let room = (remaining - least).max(0.0).min(remaining * 0.5);
                    // The header's first row holds the conversation's own actions (More): when
                    // the questions' share would cut it, it keeps that one row, as long as the
                    // questions keep a finger's height.
                    let row = 2.0 * SP_1
                        + ui.spacing().interact_size.y.max(ROW_COMPACT - 2.0 * SP_2);
                    if room < row && remaining - row >= TOUCH_TARGET {
                        row
                    } else {
                        room
                    }
                };
                let header_room = if lane_question_row {
                    header_room.min((remaining - TOUCH_TARGET - ui.spacing().item_spacing.y).max(0.0))
                } else {
                    header_room
                };
                if header_room > 0.0 && (!compact_lane || open.header) {
                    egui::ScrollArea::vertical()
                        .id_salt("conversation-header")
                        .min_scrolled_height(0.0)
                        .max_height(header_room)
                        .auto_shrink([false, true])
                        .show(ui, |ui| show_header(ui, pane, io, effects));
                }
            }
            // After the composer, which may just have taken a message to hold it.
            let composer_locked =
                locked_text(pane.held.as_ref(), io.web_outbox, &thread).is_some();
            let band = band.filter(|band| band.thread == &thread);
            let pull_request = pull_request.filter(|bar| bar.thread == &thread);
            let band_shown = progress_shown(io, &thread, band, &queue, pull_request.is_some())
                || btw.is_some();
            let remaining = ui.available_height();
            let band_room = band_room_of(remaining, conversation_height, !questions.is_empty());
            let band_room = if lane_question_row {
                band_room.min(remaining - TOUCH_TARGET)
            } else {
                band_room
            };
            // With a pull request's drawer open, the conversation log keeps its least out of
            // the whole band (the drawer, the goal, the queue and the /btw card), after the
            // question dock took its share; what does not fit scrolls inside the band.
            let log_reserve =
                log_reserve_of(pull_request.as_ref().is_some_and(|bar| bar.view.expanded));
            let dock_share = (remaining - band_room).max(0.0);
            let band_room = band_cap_of(band_room, log_reserve);
            if band_shown {
                let band_panel = egui::Panel::bottom(composer_id.with("progress"))
                    .resizable(false)
                    .max_size(band_room.max(0.0))
                    .show_separator_line(false)
                    .frame(flush(SP_1 as i8, 0))
                    .show(ui, |ui| {
                        // The panel's own height is last frame's, so a band that grew would
                        // be held at it without this.
                        ui.set_max_height((band_room - SP_1).max(0.0));
                        egui::ScrollArea::vertical()
                            .id_salt("progress-band")
                            .min_scrolled_height(0.0)
                            .max_height((band_room - SP_1).max(0.0))
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                let progress_room = ProgressRoom {
                                    details_max,
                                    pull_requests: pull_request_room(band_room),
                                };
                                progress(
                                    ui,
                                    io,
                                    &thread,
                                    (band, &queue, pull_request.as_ref()),
                                    composer_locked,
                                    progress_room,
                                    effects,
                                );
                                if let Some(card) = &btw
                                    && let Some(btw::BtwChoice::Close) =
                                        btw::btw_card(ui, card, io.link_base, details_max)
                                {
                                    effects.push(Effect::CloseBtw(thread.clone()));
                                }
                            });
                    });
                layout_probe::record(ui.ctx(), layout_probe::Slot::Band, band_panel.response.rect);
                // The panel is placed by last pass's height, which clips a queue line that just
                // appeared: its words would be drawn nowhere, as their bubble is already hidden.
                let key = composer_id.with("progress-height");
                let height = band_panel.response.rect.height();
                let changed = ui.data_mut(|data| {
                    let prior = data.get_temp::<f32>(key);
                    data.insert_temp(key, height);
                    prior.is_none_or(|prior| (prior - height).abs() > 0.5)
                });
                if changed {
                    ui.ctx().request_discard("progress band height changed");
                    ui.ctx().request_repaint();
                }
            }
            send_notice::send_notice(
                ui,
                io,
                &thread,
                &places,
                (composer_id.with("send-notice"), flush(SP_1 as i8, 0)),
                lane_question_row,
            );
            if matches!(&io.cache.legacy_questions, Some(crate::core_client::cache::LegacyQuestions::Loaded(found)) if found.iter().any(|entry| entry.thread.as_ref() == Some(&thread))) {
                let panel = egui::Panel::bottom(composer_id.with("legacy-questions"))
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(flush(SP_1 as i8, 0));
                let panel = if lane_question_row {
                    panel.max_size((ui.available_height() - TOUCH_TARGET).max(0.0))
                } else {
                    panel
                };
                panel.show(ui, |ui| questions::card::legacy_notice(ui, io.cache, Some(&thread)));
            }
            let question_row_ready = lane_question_row && ui.available_height() >= TOUCH_TARGET;
            if lane_question_row && !question_row_ready {
                redraw_compact_lane(ui, "lane question row is waiting for the footer panels");
            }
            // An already opened dock must still lay out its fields when the keyboard
            // clips it. A closed dock has no fields: omit it rather than paint part
            // of a touch target beside the warning and Send.
            if !questions.is_empty()
                && (!compact_lane || open.questions || question_row_ready)
            {
                // Read once the composer, the band and the notice have their height: inside its
                // panel the height is the panel's own, from the last frame. The questions never
                // take more than this, so the composer is never pushed out.
                let limit = ui.available_height().max(0.0);
                let room = (conversation_height * questions::card::DOCK_MAX)
                    .min(dock_room_limit_of(limit, log_reserve, dock_share));
                let mut panel = egui::Panel::bottom(composer_id.with("questions"))
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(flush(0, 0));
                let room = if compact {
                    // A bottom panel clips to its previous size by default. The scroll area
                    // must use the same height as the panel, including when the keyboard
                    // reduces the viewport, or its scroll range stops short of the clipped end.
                    let room = if compact_lane && !open.questions {
                        TOUCH_TARGET.min(limit)
                    } else {
                        room.max(TOUCH_TARGET).min(limit)
                    };
                    panel = panel.exact_size(room);
                    room
                } else {
                    room
                };
                let dock_panel = panel.show(ui, |ui| {
                    if compact_lane {
                        let was_open = open.questions;
                        ui.spacing_mut().item_spacing.y = 0.0;
                        questions::card::lane_disclosure(ui, &questions, &mut open.questions);
                        if was_open != open.questions {
                            ui.ctx().request_discard("lane question disclosure changed");
                        }
                        if !open.questions {
                            return;
                        }
                    }
                    let view = questions::card::CardView {
                        cache: io.cache,
                        connected: io.connected,
                        details: true,
                        place: "conversation",
                        selected: Some((&project, &thread)),
                        extras: None,
                    };
                    let room = questions::card::DockRoom {
                        height: if compact_lane { (room - TOUCH_TARGET).max(0.0) } else { room },
                        limit: if compact_lane { (limit - TOUCH_TARGET).max(0.0) } else { limit },
                    };
                    questions::card::dock(ui, &mut pane.questions, &view, &questions, &room, effects);
                });
                layout_probe::record(ui.ctx(), layout_probe::Slot::Dock, dock_panel.response.rect);
            }
            if compact_lane {
                open.store(ui, disclosure_id);
            }
            let log_panel = egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    thread_transcript(
                        ui,
                        pane,
                        io,
                        &thread,
                        (chips.as_ref(), branch, inline),
                        &places,
                        effects,
                    )
                });
            layout_probe::record(ui.ctx(), layout_probe::Slot::Log, log_panel.response.rect);
        });
    });
}

fn redraw_compact_lane(ui: &Ui, reason: &'static str) {
    ui.ctx().request_discard(reason);
    ui.ctx().request_repaint();
}

/// A run tab and the phase its badge follows with whether it is unread.
#[derive(Clone)]
pub struct RunTabView<'a> {
    pub tab: Option<&'a RunTab>,
    pub phase: Option<(ThreadRunPhase, bool)>,
    pub chips: Option<PullRequestChips<'a>>,
}

/// One run tab: the committed messages of a single run, as the embedded workbench's
/// transcript tab shows a subagent.
pub fn run_tab(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    cache: &Cache,
    connected: bool,
    base: Option<&Path>,
    view: RunTabView<'_>,
    effects: &mut Vec<Effect>,
) {
    let RunTabView { tab, phase, chips } = view;
    let Some(tab) = tab else {
        pane_root(ui, "Transcript", |ui| run_transcript_empty(ui, None));
        return;
    };
    pane_root(ui, &tab.title, |ui| {
        if !connected {
            ui.colored_label(
                palette().WARNING_FG,
                "Not connected to the core. Nothing runs in this window in its place.",
            );
        }
        ui.add_enabled_ui(connected, |ui| {
            let name = tab.name.as_deref();
            run_transcript_header(ui, tab.run.as_str(), name, tab.model.as_deref(), |ui| {
                if let Some((phase, unread)) = phase {
                    crate::panes::phase_indicator::phase_indicator_with_ack(ui, phase, unread);
                }
            });
            let target = Target::Run(tab.run.clone());
            pane.find.bar(ui, &target);
            let find = pane.find.frame(&target);
            run_body(
                ui,
                pane,
                RunBody {
                    cache,
                    thread: &tab.thread,
                    run: &tab.run,
                    name,
                    base,
                    chips: chips.as_ref(),
                },
                find.as_ref(),
                effects,
            );
            if let Some(frame) = find {
                pane.find.end_frame(ui.ctx(), frame);
            }
        });
    });
}

/// The run whose messages [`run_body`] draws.
pub struct RunBody<'a> {
    pub cache: &'a Cache,
    pub thread: &'a ThreadId,
    pub run: &'a RunId,
    pub name: Option<&'a str>,
    pub base: Option<&'a Path>,
    pub chips: Option<&'a PullRequestChips<'a>>,
}

/// The committed messages of a single run, without the header a dock tab puts above them:
/// the body of a run tab, and of a pane of the Subagents tab. The bodies a message asks
/// for are the pane's own, so a run shown in two places reads each one once.
pub(super) fn run_body(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    body: RunBody<'_>,
    find: Option<&super::find::FindFrame>,
    effects: &mut Vec<Effect>,
) {
    let RunBody {
        cache,
        thread,
        run,
        name,
        base,
        chips,
    } = body;
    transcript::transcript(
        ui,
        &mut pane.requested_bodies,
        TranscriptView {
            cache,
            scope: Scope::Run { thread, run },
            base,
            chips,
            branch: None,
            find,
            inline: None,
        },
        |ui| run_transcript_empty(ui, name),
        |_, _| {},
        effects,
    );
}

/// What the mark of a thread shows, for the header and the status strip alike. It is the
/// thread's, not its root run's: a stopped root with subagents still running, an approval or a
/// question of the user's anywhere in the thread (a subagent's too), and work that goes on
/// outrank how the root run itself ended or waits, as the thread list ranks them. Only when
/// none applies does the root run's phase and wait reason show; with no root run there is
/// nothing to show, and a thread with several roots whose current one is not known shows no
/// older run's phase.
fn thread_phase(
    cache: &Cache,
    thread: &ThreadId,
    root: Option<&RunId>,
    activity: Activity,
) -> Option<ThreadRunPhase> {
    if activity.stopped {
        return Some(ThreadRunPhase::Stopped);
    }
    let state = cache.threads.get(thread.as_str())?.state;
    let approval = state == ThreadState::WaitingForApproval
        || cache
            .approvals
            .values()
            .any(|a| &a.thread == thread && a.state == ApprovalState::Pending);
    if approval {
        return Some(ThreadRunPhase::Approval);
    }
    let question = state == ThreadState::WaitingForUser
        || cache.questions.values().any(|q| {
            &q.requester.thread == thread && q.is_pending() && q.target == QuestionTarget::User
        });
    if question {
        return Some(ThreadRunPhase::Question);
    }
    let current = current_root(cache, thread, root).filter(|run| &run.thread == thread);
    match run_state_of(cache, thread.as_str(), current) {
        RunState::Running => return Some(ThreadRunPhase::Running),
        RunState::Failed => return Some(ThreadRunPhase::Error),
        RunState::Stopped | RunState::Settled => {}
    }
    if state == ThreadState::Failed {
        return Some(ThreadRunPhase::Error);
    }
    current.map(run_phase)
}

/// The words of the thread's state: a failed root that an automatic wake restarted says so.
pub(super) fn status_label(
    cache: &Cache,
    thread: &ThreadId,
    root: Option<&RunId>,
    phase: Option<ThreadRunPhase>,
) -> &'static str {
    let restarted = phase == Some(ThreadRunPhase::Error)
        && current_root(cache, thread, root)
            .filter(|run| &run.thread == thread)
            .and_then(auto_restart_failure)
            .is_some();
    if restarted {
        "Failed · restarted automatically"
    } else {
        phase.map_or("New", phase_label)
    }
}

/// What the runs of a thread leave the person to stop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Activity {
    /// A root run of the thread works, or waits on the person: Stop stops it.
    pub root_active: bool,
    /// The current root was stopped while subagents still run: Stop subagents
    /// stops them.
    pub stopped: bool,
    pub running_children: usize,
    /// The thread has a root run (one without a parent) in the cache, whichever of
    /// them is current: the core took the role when it started the conversation, and
    /// the composer's role is no longer to choose.
    pub started: bool,
    /// The role of the current root run, when it is known (a thread with several roots
    /// has none before its detail names the current one).
    pub root_role: Option<RunRole>,
}

impl Activity {
    /// What the composer needs of a thread's roots, without its runs' activity.
    pub(super) fn roots_of(cache: &Cache, thread: &ThreadId, root: Option<&RunId>) -> Self {
        let started = cache
            .runs
            .values()
            .any(|run| &run.thread == thread && run.parent_run.is_none());
        // A branch has no root of its own before its first message, but the core reserved the
        // role of the conversation it was made from, and refuses another.
        let reserved = (!started)
            .then(|| super::branches::reserved_role(cache, thread))
            .flatten();
        Self {
            started: started || reserved.is_some(),
            root_role: current_root(cache, thread, root)
                .map(|run| run.role)
                .or(reserved),
            ..Self::default()
        }
    }

    /// The role messages of the thread go to: the root run's, else `chosen`.
    pub(super) fn role(self, chosen: ComposerRole) -> ComposerRole {
        match self.root_role {
            Some(RunRole::Worker) => ComposerRole::Worker,
            Some(RunRole::Orchestrator) => ComposerRole::Orchestrator,
            _ => chosen,
        }
    }
}

pub(super) fn is_active(phase: RunPhase) -> bool {
    matches!(
        phase,
        RunPhase::Pending
            | RunPhase::Running
            | RunPhase::WaitingForUser
            | RunPhase::WaitingForApproval
    )
}

/// `root` is the thread's current root run; without it, the thread's only run without
/// a parent is.
/// Only the current root's own subagents count, as the core stops (and the embedded
/// workbench counts) the live descendants of the thread's bound root alone.
pub(super) fn activity(cache: &Cache, thread: &ThreadId, root: Option<&RunId>) -> Activity {
    let runs = || cache.runs.values().filter(|run| &run.thread == thread);
    let root_active = runs().any(|run| run.parent_run.is_none() && is_active(run.phase));
    let current = current_root(cache, thread, root);
    let running_children = current.map_or(0, |current| live_descendants(cache, current).len());
    Activity {
        root_active,
        stopped: !root_active
            && running_children > 0
            && current.is_some_and(|run| run.phase == RunPhase::Cancelled),
        running_children,
        ..Activity::roots_of(cache, thread, root)
    }
}

/// Every live descendant of `current` the cache holds, grandchildren included: what the core
/// stops as the live descendants of the thread's bound root.
fn live_descendants(cache: &Cache, current: &RunSummary) -> Vec<RunId> {
    cache
        .runs
        .values()
        .filter(|run| is_active(run.phase) && descends_from(cache, run, &current.id))
        .map(|run| run.id.clone())
        .collect()
}

/// The execution the core says an automatic wake restarted and that failed again, when `run` is a
/// root in `Failed` (the core clears it once a Stop completes).
pub(super) fn auto_restart_failure(run: &RunSummary) -> Option<&RunId> {
    run.parent_run
        .is_none()
        .then_some(())
        .filter(|()| run.phase == RunPhase::Failed)
        .and(run.automatic_wake_failure.as_ref())
}

/// The Stop the person is shown: the current root and what that Stop stops. Only the current
/// root decides (another root of the thread that is active does not), and a root the cache
/// cannot name, or a set too large to send whole, offers no Stop at all. The buttons, Escape
/// and their label and count are all derived from this one value, in the frame they are drawn.
pub(super) fn stop_chat(
    cache: &Cache,
    thread: &ThreadId,
    root: Option<&RunId>,
) -> Option<StopChat> {
    let current = current_root(cache, thread, root).filter(|run| &run.thread == thread)?;
    let expected = if is_active(current.phase) {
        ObservedStop::RootOnly
    } else if let Some(execution) = auto_restart_failure(current) {
        ObservedStop::AutomaticWakeFailure {
            execution: execution.clone(),
        }
    } else if current.phase == RunPhase::Cancelled {
        let mut live_descendants = live_descendants(cache, current);
        if live_descendants.is_empty() || live_descendants.len() > MAX_STOP_DESCENDANTS {
            return None;
        }
        live_descendants.sort();
        ObservedStop::Subagents { live_descendants }
    } else {
        return None;
    };
    Some(StopChat {
        thread: thread.clone(),
        expected_root: current.id.clone(),
        expected,
    })
}

/// The thread's current root run: `root`, the one its detail names, or without it the
/// thread's only run without a parent.
pub(super) fn current_root<'c>(
    cache: &'c Cache,
    thread: &ThreadId,
    root: Option<&RunId>,
) -> Option<&'c RunSummary> {
    match root {
        Some(root) => cache.runs.get(root.as_str()),
        None => {
            let mut roots = cache
                .runs
                .values()
                .filter(|run| &run.thread == thread && run.parent_run.is_none());
            roots.next().filter(|_| roots.next().is_none())
        }
    }
}

/// Whether `root` is among the ancestors of `run`, walking the parents the cache knows.
fn descends_from(cache: &Cache, run: &RunSummary, root: &RunId) -> bool {
    let mut parent = run.parent_run.as_ref();
    // A parent chain is at most as long as the runs known; this also ends a cycle.
    for _ in 0..cache.runs.len() {
        match parent {
            Some(id) if id == root => return true,
            Some(id) => {
                parent = cache
                    .runs
                    .get(id.as_str())
                    .and_then(|run| run.parent_run.as_ref())
            }
            None => return false,
        }
    }
    false
}

/// The header row width from which the Agent context icon sits in it. Below it the row, which
/// fills a narrow pane to the edge without the icon, would overflow.
const CONTEXT_ICON_MIN_WIDTH: f32 = 280.0;

/// What `Send queued sooner` does: its hover and its accessible description.
pub(super) const SEND_SOONER_ABOUT: &str = "Delivers queued messages at the next model request instead of when the agent stops. Doesn't interrupt the current reply.";

fn send_queued_sooner(thread: &ThreadId) -> Effect {
    Effect::send(command(Command::Conversation(
        ConversationCommand::DeliverFollowUpsNextTurn(ThreadTarget {
            thread: thread.clone(),
        }),
    )))
}

#[allow(clippy::too_many_arguments)]
fn header(
    ui: &mut Ui,
    io: &ConversationIo<'_>,
    thread: &ThreadId,
    root: Option<&RunId>,
    activity: Activity,
    stop: Option<&StopChat>,
    effects: &mut Vec<Effect>,
) {
    let compact_lane = compact_lane::enabled(ui, io.cache, thread);
    let title = io
        .cache
        .threads
        .get(thread.as_str())
        .map_or("New conversation", |t| t.title.as_str());
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(SP_1 as i8, SP_1 as i8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.set_min_height(ROW_COMPACT - 2.0 * SP_2);
                // The row is already as wide as a narrow pane: a further icon there would push the
                // whole conversation out of it, so a pane too narrow for it offers the action in More.
                let room_for_context = ui.available_width() >= CONTEXT_ICON_MIN_WIDTH;
                phase_circle(ui, thread_phase(io.cache, thread, root, activity));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let more = ui.menu_button(icons::DOTS_THREE, |ui| {
                        // Stops the run and leaves the draft as it is.
                        if let Some(stop) = stop {
                            let label = stop_run_label(stop);
                            // Named by what it stops, so a press that began on the item of another
                            // run or scope is not a click of this one.
                            let waiting = click_ops::shown(ui.ctx()).stopping(stop);
                            let item = ui
                                .push_id(stop_target(stop), |ui| {
                                    ui.add_enabled(
                                        !io.sync_shown && !waiting,
                                        egui::Button::new(icons::with_icon(icons::STOP, label)),
                                    )
                                })
                                .inner;
                            accessible(&item, label);
                            if item.clicked() {
                                effects.push(Effect::send(stop_action(stop)));
                                ui.close();
                                ui.ctx().request_discard("show the button as waiting");
                            }
                        }
                        if !room_for_context {
                            let context =
                                ui.button(icons::with_icon(icons::STACK, "Agent context"));
                            accessible(&context, "Agent context");
                            if context.clicked() {
                                effects.push(Effect::OpenContext(ContextTarget::LatestOf(
                                    thread.clone(),
                                )));
                                ui.close();
                            }
                        }
                        let sooner =
                            ui.button(icons::with_icon(icons::QUEUE, "Send queued sooner"));
                        accessible(&sooner, "Send queued sooner");
                        // The name stays short; the description is for assistive technology, and
                        // is set every frame, not only while the item is hovered.
                        ui.ctx().accesskit_node_builder(sooner.id, |node| {
                            node.set_description(SEND_SOONER_ABOUT);
                        });
                        if sooner.on_hover_text(SEND_SOONER_ABOUT).clicked() {
                            effects.push(send_queued_sooner(thread));
                            ui.close();
                        }
                    });
                    labeled(more.response, "More").on_disabled_hover_text("More");
                    // The Web has no preview area to show.
                    if !crate::core_client::web_shell::is_web(ui.ctx())
                        && icon_button(ui, icons::BROWSER, "Preview")
                            .on_hover_text("Show the preview area")
                            .clicked()
                    {
                        effects.push(Effect::Reveal(FeatureId::Browser));
                    }
                    if icon_button(ui, icons::PACKAGE, "Artifacts")
                        .on_hover_text("Show what this thread produced")
                        .clicked()
                    {
                        effects.push(Effect::Reveal(FeatureId::Artifacts));
                    }
                    if room_for_context
                        && icon_button(ui, icons::STACK, "Agent context")
                            .on_hover_text("Context this thread's run received")
                            .clicked()
                    {
                        effects.push(Effect::OpenContext(ContextTarget::LatestOf(thread.clone())));
                    }
                    if !compact_lane {
                        let response = fill_label(ui, h3(title), ROW_DENSE, egui::Sense::hover());
                        let label = format!("Thread: {title}");
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::Label, true, &label)
                        });
                    }
                });
            });
            let usage = io.thread_usage.filter(|usage| &usage.thread == thread);
            let (total_text, total_hint) = total_cost(usage);
            let cost = muted(format!("Total cost {total_text}"));
            if let Some(model) = io.root_model {
                let cost = egui::WidgetText::from(cost).into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::TextStyle::Body,
                );
                // Keep the cost label's row height when the read arrives so the transcript
                // doesn't move. A default horizontal row reserves button height instead.
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), cost.size().y),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let model_width =
                            ui.available_width() - cost.size().x - ui.spacing().item_spacing.x;
                        if model_width > 0.0 {
                            ui.scope(|ui| {
                                ui.set_max_width(model_width);
                                ui.add(
                                    egui::Label::new(muted(model))
                                        .truncate()
                                        .show_tooltip_when_elided(false),
                                )
                                .on_hover_text(model);
                            });
                        }
                        ui.label(cost).on_hover_text(total_hint);
                    },
                );
            } else {
                ui.label(cost).on_hover_text(total_hint);
            }
        });
    ui.separator();
    if !activity.root_active
        && let Some(reason) = continue_refusal(io, thread)
    {
        refusal_notice(ui, "Last Continue was refused", reason);
    }
    if io
        .cache
        .threads
        .get(thread.as_str())
        .is_some_and(|summary| summary.lane_delivery_scan_stalled)
    {
        crate::panes::lane_widgets::delivery_stalled_banner(ui);
    }
}

/// The lane card of a lane's conversation, under its header as in the embedded workbench.
/// Resuming held notices goes through the lanes feature, which knows the lead's root run;
/// continuing the lead is the same command as the header's Continue, for the lead.
fn lane_card(
    ui: &mut Ui,
    cache: &Cache,
    card: &LaneCardView<'_>,
    role: ComposerRole,
    lead_refusal: Option<&str>,
    effects: &mut Vec<Effect>,
) {
    let lead_project = cache
        .threads
        .get(card.lead.as_str())
        .map(|lead| lead.project.clone());
    // The card is drawn in the conversation of its lane's thread, so that one is selected.
    let lane_thread = cache.threads.get(card.summary.thread_id.as_str());
    let mut asked = Vec::new();
    let choice = soft_frame(palette().SURFACE)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            lane_body(
                ui,
                card,
                CardPlace::Conversation {
                    can_continue: lead_project.is_some(),
                },
                LaneRefs {
                    cache,
                    selected: lane_thread.map(|thread| (&thread.project, &thread.id)),
                    asked: &mut asked,
                    in_place: None,
                    lane: None,
                },
            )
        })
        .inner;
    effects.extend(asked.into_iter().map(CardCandidate::effect));
    if let Some(reason) = lead_refusal {
        refusal_notice(ui, "Continue lead was refused", reason);
    }
    match choice {
        Some(CardChoice::ResumeNotifications) => {
            effects.push(Effect::Lane(LaneCardAction::ResumeNotifications {
                lane: card.summary.lane_id.clone(),
            }));
        }
        Some(CardChoice::ContinueLead) => {
            if let Some(project) = lead_project {
                effects.push(Effect::send(command(Command::Conversation(
                    ConversationCommand::ContinueChat(ContinueChat {
                        project,
                        thread: card.lead.clone(),
                        composer_role: role,
                        model_preference: None,
                    }),
                ))));
            }
        }
        None => {}
    }
}

/// The core's reason for refusing the last Continue (or message) of `thread` that settled in
/// this window, while it is the latest one that did.
fn continue_refusal<'a>(io: &ConversationIo<'a>, thread: &ThreadId) -> Option<&'a str> {
    io.continue_outcomes
        .get(thread.as_str())
        .and_then(|(_, refusal)| refusal.as_deref())
}

/// The refusal of a Continue, on a row of its own that wraps: the reason and what to do about
/// it are too long for the row of buttons.
fn refusal_notice(ui: &mut Ui, what: &str, reason: &str) {
    ui.add(
        egui::Label::new(RichText::new(format!("{what}: {reason}")).color(palette().WARNING_FG))
            .wrap(),
    );
}

/// The name of the More menu's item that stops what `stop` stops.
pub(super) fn stop_run_label(stop: &StopChat) -> &'static str {
    match stop.expected {
        ObservedStop::RootOnly | ObservedStop::AutomaticWakeFailure { .. } => "Stop run",
        ObservedStop::Subagents { .. } => "Stop agents",
    }
}

/// The Continue of the composer's round button: what the header's Continue sent.
pub(super) fn continue_action(
    project: &ProjectId,
    thread: &ThreadId,
    role: ComposerRole,
) -> Action {
    command(Command::Conversation(ConversationCommand::ContinueChat(
        ContinueChat {
            project: project.clone(),
            thread: thread.clone(),
            composer_role: role,
            model_preference: None,
        },
    )))
}

/// What a press of the Stop acts on: the thread, the root and the scope (with the execution of an
/// automatic restart) it was drawn for. Widget ids built from it differ when the target does.
pub(super) fn stop_target(stop: &StopChat) -> String {
    format!(
        "stop:{}:{}:{:?}",
        stop.thread.as_str(),
        stop.expected_root.as_str(),
        stop.expected
    )
}

/// The click carries what was shown, built in the frame the button was drawn.
pub(super) fn stop_action(stop: &StopChat) -> Action {
    command(Command::Execution(ExecutionCommand::StopChat(stop.clone())))
}

fn command(command: Command) -> Action {
    Action::Command {
        command,
        draft: None,
    }
}

fn thread_transcript(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    io: &ConversationIo<'_>,
    thread: &ThreadId,
    (chips, branch, inline): (
        Option<&PullRequestChips<'_>>,
        Option<BranchView<'_>>,
        Option<super::inline_live::InlineHost<'_>>,
    ),
    places: &[(u64, outbox::Place)],
    effects: &mut Vec<Effect>,
) {
    let waiting_on_question = !questions::open_groups(io.cache, thread).is_empty();
    let approvals = pending_approvals(io.cache, thread);
    let notices = pane
        .notices
        .get(thread.as_str())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let held = pane
        .held
        .as_ref()
        .is_some_and(|held| held.thread == *thread);
    let locked = locked_text(pane.held.as_ref(), io.web_outbox, thread).is_some();
    let waiting = waiting_on_question
        || !approvals.is_empty()
        || !notices.is_empty()
        || held
        || io.web_outbox.of_thread(thread).next().is_some();
    // While older pages exist, the thread may have messages that are not read yet.
    let older = io
        .cache
        .older
        .get(thread.as_str())
        .is_some_and(Option::is_some);
    // The first page is read on its own (a selection, a reconnect, a resync); only a read
    // that failed needs the person, and the empty-conversation text would misreport it.
    let failed = io.cache.history_read_failed(thread.as_str());
    // A conversation whose first page was not asked for (the cut is being replaced, and the
    // new one is asked for it once it is in) is still loading, not empty.
    let loading = io.cache.history_loading(thread.as_str())
        || (io.syncing
            && io.cache.want_history(thread.as_str())
            && io.cache.threads.contains_key(thread.as_str()));
    if failed {
        ui.horizontal(|ui| {
            ui.label(muted("History unavailable"));
            let side = ROW_DENSE - SP_1;
            let retry = ui.add_enabled(
                io.connected && !loading,
                ghost(icon_text(icons::ARROWS_CLOCKWISE)).min_size(egui::vec2(side, side)),
            );
            // While it is off the button still says what it is.
            if labeled(retry, "Retry history")
                .on_disabled_hover_text("Retry history")
                .clicked()
            {
                effects.push(Effect::send(Action::History(thread.clone(), None, false)));
            }
        });
    }
    transcript::explain::begin(ui.ctx());
    let target = Target::Thread(thread.clone());
    let find = pane.find.frame(&target);
    transcript::render_transcript(
        ui,
        &mut pane.requested_bodies,
        TranscriptView {
            cache: io.held_transcript.unwrap_or(io.cache),
            scope: Scope::Thread(thread),
            base: io.link_base,
            chips,
            branch,
            find: find.as_ref(),
            // A held cut is the screen of before: its cards stay what they were.
            inline: inline.filter(|_| io.held_transcript.is_none()),
        },
        |ui| {
            if !waiting && !older && !failed && !loading {
                empty_state(ui, "Start the conversation", "Type a message below", None);
            }
        },
        |ui, effects| {
            for approval in approvals {
                approval_card(
                    ui,
                    io.cache,
                    (&mut pane.approval_reads, io.connected),
                    approval,
                    effects,
                );
            }
            for notice in notices {
                event_line(ui, icons::INFO, notice, palette().TEXT_MUTED, None);
            }
            if io.web_outbox.desktop() {
                outbox::show_desktop(ui, io.web_outbox, thread, places, locked, effects);
            } else {
                outbox::show(ui, io.web_outbox, thread, places, locked, effects);
            }
        },
        effects,
        io.held_transcript.is_some(),
    );
    if let Some(selection) = transcript::explain::finish(ui, thread, io.connected) {
        composer::explain(pane, thread, &selection, effects);
    }
    if let Some(frame) = find {
        pane.find.end_frame(ui.ctx(), frame);
    }
}

fn pending_approvals<'a>(cache: &'a Cache, thread: &ThreadId) -> Vec<&'a ApprovalView> {
    cache
        .approvals
        .values()
        .filter(|a| &a.thread == thread && a.state == ApprovalState::Pending)
        .collect()
}

/// An approval card for Decisions, which lists the approvals of many conversations: the same
/// card as the conversation's, with the same rule that Approve waits for the whole input.
pub(in crate::core_client) fn inbox_approval(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    cache: &Cache,
    connected: bool,
    approval: &ApprovalView,
    effects: &mut Vec<Effect>,
) {
    approval_card(
        ui,
        cache,
        (&mut pane.approval_reads, connected),
        approval,
        effects,
    );
}

fn approval_card(
    ui: &mut Ui,
    cache: &Cache,
    (reads, connected): (&mut BTreeSet<String>, bool),
    approval: &ApprovalView,
    effects: &mut Vec<Effect>,
) {
    let input = cache.approval_inputs.get(approval.id.as_str());
    if input.is_none()
        && connected
        && !crate::core_client::reads_held(ui.ctx())
        && (eval_approval::reads_input_unasked(&approval.tool_name)
            || discord_approval::reads_input_unasked(&approval.tool_name))
        && reads.insert(approval.id.to_string())
    {
        effects.push(Effect::send(Action::ApprovalInput(approval.clone())));
    }
    ui.push_id(("approval", approval.id.as_str()), |ui| {
        request_card(ui, "Tool approval needed", R_SM, |ui| {
            ui.add(egui::Label::new(RichText::new(&approval.tool_name).strong()).wrap());
            if let Some(input) = input {
                discord_approval::show(ui, &approval.tool_name, input);
            }
            match input {
                Some(input) => {
                    if !eval_approval::show(ui, &approval.tool_name, input) {
                        full_input(ui, input);
                    }
                }
                None => {
                    full_input(ui, &approval.summary);
                    if approval.summary_truncated {
                        ui.colored_label(
                            palette().WARNING_FG,
                            "This summary is shortened. Do not approve before reading the full input.",
                        );
                    }
                    if ui
                        .add_enabled(
                            !crate::core_client::reads_held(ui.ctx()),
                            ghost(icons::with_icon(icons::EYE, "Show full input")),
                        )
                        .clicked()
                    {
                        effects.push(Effect::send(Action::ApprovalInput(approval.clone())));
                    }
                }
            }
            let target = click_ops::Target::Approval(approval.id.clone());
            ui.horizontal_wrapped(|ui| {
                let waiting = click_ops::shown(ui.ctx()).pending(&target);
                for (label, kind, decision) in [
                    ("Approve", click_ops::Kind::Approve, ApprovalDecision::Approve),
                    ("Reject", click_ops::Kind::Reject, ApprovalDecision::Deny),
                ] {
                    if waiting == Some(kind) {
                        let button = egui::Button::new(hidden_text(label));
                        pending_button(ui, button, kind.progress());
                        continue;
                    }
                    // While one of the two waits, the other is off too.
                    let enabled = waiting.is_none()
                        && (decision == ApprovalDecision::Deny || input.is_some())
                        && !crate::core_client::changes_off(ui.ctx());
                    if ui
                        .add_enabled(enabled, egui::Button::new(label))
                        .on_disabled_hover_text(if waiting.is_some() {
                            "Waiting for the core"
                        } else {
                            "Read the full input first"
                        })
                        .clicked()
                    {
                        effects.push(Effect::send(command(Command::Approvals(
                            ApprovalsCommand::DecideToolApproval(DecideToolApproval {
                                approval_id: approval.id.clone(),
                                core_epoch: approval.core_epoch,
                                approval_revision: approval.revision,
                                decision,
                            }),
                        ))));
                        ui.ctx().request_discard("show the button as waiting");
                    }
                }
            });
            click_ops::lines(ui, &[target]);
        });
    });
}

/// With questions open the band leaves them their share of the conversation (`DOCK_MAX`),
/// and when there is not that much room it still leaves them `DOCK_MIN` and keeps at most
/// half of what remains; what does not fit scrolls inside it. Its scroll area is there
/// either way, so the goal's expanded state does not depend on a question being open.
/// `remaining` is the height left for the band, the questions and the conversation log.
fn band_room_of(remaining: f32, conversation_height: f32, questions_open: bool) -> f32 {
    if !questions_open {
        return remaining;
    }
    let share = |part: f32| remaining - conversation_height * part;
    share(questions::card::DOCK_MAX).max(share(questions::card::DOCK_MIN).min(remaining * 0.5))
}

/// What the conversation log keeps at least while a pull request's drawer is open.
fn log_reserve_of(drawer_open: bool) -> f32 {
    if drawer_open {
        pull_request_widgets::LOG_MIN_HEIGHT
    } else {
        0.0
    }
}

/// The outer height cap of the whole band: `band_room`, what the question dock left it, less
/// what the log keeps.
fn band_cap_of(band_room: f32, log_reserve: f32) -> f32 {
    (band_room - log_reserve).max(0.0)
}

/// The most the question dock takes by default of `available`, the height left after the band:
/// it leaves the log its `log_reserve` too, but never gives up `dock_share`, the share the
/// band left it first.
fn dock_room_limit_of(available: f32, log_reserve: f32, dock_share: f32) -> f32 {
    available.min((available - log_reserve).max(dock_share))
}

/// The most the pull requests' drawer may add up to in a band capped at `band_cap`: less the
/// band's top margin. The cap already leaves the question dock its share and the log its least.
fn pull_request_room(band_cap: f32) -> f32 {
    (band_cap - SP_1).max(0.0)
}

/// What the band is given to fit in.
#[derive(Clone, Copy)]
struct ProgressRoom {
    /// The tallest the goal's expanded details grow.
    details_max: f32,
    /// What the pull requests' drawer may take (see [`pull_request_room`]).
    pull_requests: f32,
}

/// The queued follow-ups, the goal, the plan and the pull requests of `thread` in one band
/// above the composer.
fn progress(
    ui: &mut Ui,
    io: &ConversationIo<'_>,
    thread: &ThreadId,
    (band, queue_view, pull_request): (
        Option<ExecutionBand<'_>>,
        &QueueView,
        Option<&PullRequestBar<'_>>,
    ),
    composer_locked: bool,
    room: ProgressRoom,
    effects: &mut Vec<Effect>,
) {
    let cache = io.cache;
    let receipts = queued_receipts(cache, thread);
    let queue_shown = queue_visible(cache, thread, queue_view, &receipts);
    let goal = band.and_then(|band| {
        band.goal
            .map(|goal| goal_view(thread, goal, band.goal_press))
    });
    let queue = queue_shown.then_some(|ui: &mut Ui| {
        queue::queue_rows(ui, io, &receipts, thread, queue_view, composer_locked)
    });
    let output = progress_band(
        ui,
        thread.as_str(),
        goal.as_ref(),
        queue,
        room.details_max,
        band.map(|band| band.plan),
        pull_request.map(|bar| pull_request_widgets::PullRequestBand {
            view: &bar.view,
            room: room.pull_requests,
        }),
    );
    effects.extend(output.queue_action);
    effects.extend(output.action.map(Effect::Goal));
    if output.open_plan {
        effects.push(Effect::Open(CoreTab::Plan));
    }
    if let (Some(bar), Some(choice)) = (pull_request, output.pull_request) {
        effects.push(Effect::PullRequest(bar.action(choice)));
    }
}

/// Whether the band has a queue row, a goal, a plan row or pull requests to draw.
fn progress_shown(
    io: &ConversationIo<'_>,
    thread: &ThreadId,
    band: Option<ExecutionBand<'_>>,
    queue_view: &QueueView,
    pull_requests: bool,
) -> bool {
    pull_requests
        || queue_visible(
            io.cache,
            thread,
            queue_view,
            &queued_receipts(io.cache, thread),
        )
        || band.is_some_and(|band| band.goal.is_some() || band.plan.has_row())
}

fn queue_visible(
    cache: &Cache,
    thread: &ThreadId,
    queue_view: &QueueView,
    receipts: &[&InputReceipt],
) -> bool {
    !receipts.is_empty()
        || queue_view
            .failure
            .as_ref()
            .is_some_and(|f| &f.thread == thread)
        || matches!(
            cache.receipt_read(thread.as_str()),
            Some(ReceiptRead::Failed(_))
        )
}

fn goal_view<'a>(
    thread: &'a ThreadId,
    goal: &'a GoalView,
    press: GoalPress<'a>,
) -> GoalBandView<'a> {
    GoalBandView {
        thread_id: thread.as_str(),
        goal_id: goal.goal.as_str(),
        objective: &goal.objective,
        phase: match goal.phase {
            GoalPhase::Working => GoalPhaseView::Working,
            GoalPhase::Checking => GoalPhaseView::Checking,
            GoalPhase::Reviewing => GoalPhaseView::Reviewing,
            GoalPhase::Repairing => GoalPhaseView::Repairing,
            GoalPhase::Complete => GoalPhaseView::Complete,
            GoalPhase::Blocked => GoalPhaseView::Blocked,
        },
        review_enabled: goal.review_enabled,
        checks_paused: goal.checks_paused,
        work_stopped: goal.work_stopped,
        reason: goal.reason.as_deref(),
        review_round: goal.review_round,
        max_review_rounds: goal.max_review_rounds,
        criteria: &goal.criteria,
        checks: goal
            .checks
            .iter()
            .filter_map(|check| {
                Some(GoalCheckRow {
                    criterion: usize::try_from(check.criterion).ok()?,
                    met: check.met,
                    evidence: &check.evidence,
                })
            })
            .collect(),
        findings: &goal.findings,
        original_request: None,
        usage: None,
        press,
    }
}

fn queued_receipts<'a>(cache: &'a Cache, thread: &ThreadId) -> Vec<&'a InputReceipt> {
    cache
        .receipts
        .values()
        .filter(|r| queue::is_queued(r, thread))
        .collect()
}

/// What the status line shows of the selected thread besides its phase: the usage the core
/// answered, its wall time, and the moment that time is shown at.
#[derive(Clone, Copy)]
struct StatusUsage<'a> {
    usage: Option<&'a ThreadUsage>,
    wall: Option<WallSample>,
    now: Instant,
}

/// The one metric of a conversation the core has not seen yet, under its composer: it has
/// run for no time, and nothing is asked of the core for it.
pub(super) fn new_conversation_wall(ui: &mut Ui) {
    ui.horizontal_wrapped(|ui| {
        ui.add_space(SP_2);
        metric_detailed(ui, NEW_CONVERSATION_WALL, THREAD_WALL_HINT, false);
    });
}

const NEW_CONVERSATION_WALL: &str = "wall 0s";

fn status_strip(
    ui: &mut Ui,
    cache: &Cache,
    thread: &ThreadId,
    root: Option<&RunId>,
    activity: Activity,
    shown: StatusUsage<'_>,
) {
    let current = current_root(cache, thread, root).filter(|run| &run.thread == thread);
    // The three named metrics make the row longer than the unnamed rates they replaced; a
    // tighter gap between items keeps them on the row the unnamed rates shared.
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.horizontal_wrapped(|ui| {
            ui.add_space(SP_2);
            let phase = thread_phase(cache, thread, root, activity);
            phase_circle(ui, phase);
            let state = status_label(cache, thread, root, phase);
            ui.label(muted(state).size(FONT_SMALL));
            status_metrics(ui, cache, thread, root, current, &shown);
            // A conversation the core has not seen yet has run for no time; a known one the core
            // has not answered for shows a dash.
            let known = cache.threads.contains_key(thread.as_str());
            let wall_label = if known || shown.wall.is_some() {
                wall_text(shown.wall.as_ref(), shown.now)
            } else {
                NEW_CONVERSATION_WALL.to_owned()
            };
            metric_detailed(ui, &wall_label, THREAD_WALL_HINT, false);
            crate::core_client::idle_countdown::show(
                ui,
                current.and_then(|run| run.idle_compact_due_at),
            );
            if shown.wall.is_some_and(|wall| wall.running()) {
                ui.ctx().request_repaint_after(WALL_REPAINT);
            }
        });
    });
}

fn status_metrics(
    ui: &mut Ui,
    cache: &Cache,
    thread: &ThreadId,
    root: Option<&RunId>,
    current: Option<&RunSummary>,
    shown: &StatusUsage<'_>,
) {
    let usage = shown.usage.filter(|usage| &usage.thread == thread);
    let latest = usage
        .and_then(|usage| usage.current_root_latest.as_ref())
        .filter(|latest| root.or_else(|| current.map(|run| &run.id)) == Some(&latest.run))
        .map_or_else(Default::default, |latest| latest.latest);
    let average = usage.map_or_else(Default::default, |usage| usage.conversation_average);
    let main_agent = usage.map(|usage| &usage.conversation);
    metric_detailed(
        ui,
        &cost_text(main_agent),
        &cost_hint("Main agent cost (excludes subagents)", main_agent),
        false,
    );
    metric_detailed(ui, &cache_text(&latest), &cache_hint(main_agent), false);
    if let Some(notice) = root
        .or_else(|| current.map(|run| &run.id))
        .and_then(|run| cache.cache_notices.get(run.as_str()))
    {
        let (label, hint) = cache_notice(notice);
        metric_detailed(ui, &label, &hint, true);
    }
    let latest_tps = tps_value(
        latest.generation_tokens_per_second_x10,
        latest.tokens_per_second_x10,
    );
    let average_tps = tps_value(
        average.generation_tokens_per_second_x10,
        average.tokens_per_second_x10,
    );
    if latest_tps.is_some() || average_tps.is_some() {
        let hint = tps_tooltip(&format!(
            "Latest: {} tok/s; average: {} tok/s",
            rate_value(latest.generation_tokens_per_second_x10),
            rate_value(average.generation_tokens_per_second_x10),
        ));
        metric_detailed(
            ui,
            &format!(
                "TPS {} tok/s (avg {})",
                latest_tps.as_deref().unwrap_or("—"),
                average_tps.as_deref().unwrap_or("—"),
            ),
            &hint,
            false,
        );
    }
    metric_detailed(
        ui,
        &format!(
            "TTFT {} (avg {})",
            ttft_text(latest.generation_ttft_ms),
            ttft_text(average.generation_ttft_ms),
        ),
        &format!(
            "{TTFT_HINT}\nShown: latest root request; average: retained requests of the conversation's root runs."
        ),
        false,
    );
    let (label, hint) = context_metric(current.and_then(|run| run.context));
    metric_detailed(ui, &label, &hint, false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };
    use workbench_protocol::namespaces::diagnostics::{
        RequestTiming, RootTiming, UsageTotals, UsageValue,
    };

    fn cache(runs: &[(&str, Option<&str>, &str)]) -> Cache {
        let mut cache = Cache::default();
        for (id, parent, phase) in runs {
            let run: RunSummary = serde_json::from_value(serde_json::json!({
                "id": id, "thread": "thr", "role": "worker", "phase": phase,
                "revision": "1", "parent_run": parent,
            }))
            .unwrap();
            cache.runs.insert((*id).into(), run);
        }
        cache
    }

    // Given: 700 points left for the band, the question dock and the log, of a conversation 800 high
    // When: the band's cap and the drawer's room are made, without and with questions open
    // Then: the dock's share (`DOCK_MAX` of the conversation) is taken first, then the log's
    // least comes off the whole band's cap, and the drawer gets that less the band's margin;
    // with too little room the dock keeps `DOCK_MIN`, and none of it is ever negative
    #[test]
    fn the_bands_cap_leaves_the_dock_its_share_first_and_the_log_its_least_after_it() {
        let log = pull_request_widgets::LOG_MIN_HEIGHT;
        let without = band_room_of(700.0, 800.0, false);
        assert_eq!(without, 700.0);
        assert_eq!(band_cap_of(without, 0.0), 700.0, "no drawer, no reserve");
        assert_eq!(band_cap_of(without, log), 700.0 - log);
        assert_eq!(
            pull_request_room(band_cap_of(without, log)),
            700.0 - log - SP_1
        );

        let dock = 800.0 * questions::card::DOCK_MAX;
        let with = band_room_of(700.0, 800.0, true);
        assert_eq!(with, 700.0 - dock);
        assert_eq!(band_cap_of(with, log), 700.0 - dock - log);
        assert_eq!(
            pull_request_room(band_cap_of(with, log)),
            700.0 - dock - log - SP_1
        );

        let cramped = band_room_of(300.0, 800.0, true);
        assert_eq!(cramped, 300.0 - 800.0 * questions::card::DOCK_MIN);
        assert_eq!(band_cap_of(cramped, log), 0.0, "never negative");
        assert_eq!(pull_request_room(0.0), 0.0, "never negative");
    }

    // Given: conversations of every height, with and without questions, a drawer open
    // When: the band takes its whole cap and the dock takes what it may by default
    // Then: the log keeps its least, or all the band had left (under the least) when the dock
    // took its share first; the dock is never left under its share
    #[test]
    fn the_log_and_the_dock_both_keep_what_they_are_owed_at_every_height() {
        let log = pull_request_widgets::LOG_MIN_HEIGHT;
        for height in (150_u16..1400).step_by(10) {
            let conversation = f32::from(height);
            let remaining = conversation - 90.0;
            for questions_open in [false, true] {
                let room = band_room_of(remaining, conversation, questions_open);
                let share = (remaining - room).max(0.0);
                let band = band_cap_of(room, log);
                let available = remaining - band;
                let dock = if questions_open {
                    (conversation * questions::card::DOCK_MAX)
                        .min(dock_room_limit_of(available, log, share))
                } else {
                    0.0
                };
                let log_left = remaining - band - dock;
                assert!(
                    log_left >= log.min(room) - 0.01,
                    "{conversation} (questions: {questions_open}): the log keeps {log_left}"
                );
                if questions_open {
                    assert!(
                        dock >= share.min(conversation * questions::card::DOCK_MAX) - 0.01,
                        "{conversation}: the dock keeps {dock} of {share}"
                    );
                }
            }
        }
    }

    #[test]
    fn status_strip_ignores_an_old_roots_latest_but_keeps_the_conversation_average() {
        let thread = ThreadId::new("thr").unwrap();
        let root = RunId::new("current").unwrap();
        let mut cache = cache(&[("old", None, "done"), ("current", None, "running")]);
        cache.runs.get_mut("old").unwrap().context = Some(RunContextUsage {
            used_tokens: 4_000,
            window_tokens: 4_000,
        });
        cache.runs.get_mut("current").unwrap().context = Some(RunContextUsage {
            used_tokens: 3_000,
            window_tokens: 12_000,
        });
        let usage = ThreadUsage {
            wall_ms: 0,
            running: false,
            thread: thread.clone(),
            total: Default::default(),
            conversation: Default::default(),
            current_root_latest: Some(RootTiming {
                run: RunId::new("old").unwrap(),
                latest: RequestTiming {
                    tokens_per_second_x10: Some(333),
                    ttft_ms: Some(840),
                    generation_tokens_per_second_x10: Some(456),
                    // Deliberately different from `ttft_ms` (840): the strip must show the
                    // generation-inclusive TTFT.
                    generation_ttft_ms: Some(300),
                    ..Default::default()
                },
            }),
            conversation_average: RequestTiming {
                tokens_per_second_x10: Some(500),
                ttft_ms: Some(1_200),
                generation_tokens_per_second_x10: Some(789),
                // Deliberately different from `ttft_ms` (1_200): the strip must show the
                // generation-inclusive TTFT.
                generation_ttft_ms: Some(900),
                ..Default::default()
            },
            lanes: Default::default(),
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(260.0, 160.0))
            .build_ui(|ui| {
                status_strip(
                    ui,
                    &cache,
                    &thread,
                    Some(&root),
                    Activity::default(),
                    StatusUsage {
                        usage: Some(&usage),
                        wall: None,
                        now: Instant::now(),
                    },
                );
            });
        harness.run();
        harness.get_by_label("TPS — tok/s (avg 78.9)");
        harness.get_by_label("TTFT — (avg 900ms)");
        harness.get_by_label("ctx 25%");
        assert!(harness.query_by_label("ctx 100%").is_none());
        assert!(
            harness
                .query_by_label("TPS 45.6 tok/s (avg 78.9)")
                .is_none()
        );
        assert!(
            harness.query_by_label("TTFT — (avg 1.2s)").is_none(),
            "the old ttft_ms is not what the strip shows"
        );
        assert_eq!(harness.query_all_by_label("$—").count(), 1);
    }

    #[test]
    fn status_strip_shows_generation_and_explains_both_latest_and_average_tps() {
        use egui_kittest::{Harness, kittest::Queryable};
        let thread = ThreadId::new("thr").unwrap();
        let root = RunId::new("current").unwrap();
        let cache = cache(&[("current", None, "running")]);
        let usage = ThreadUsage {
            wall_ms: 0,
            running: false,
            thread: thread.clone(),
            total: Default::default(),
            conversation: Default::default(),
            current_root_latest: Some(RootTiming {
                run: root.clone(),
                latest: RequestTiming {
                    tokens_per_second_x10: Some(333),
                    generation_tokens_per_second_x10: Some(456),
                    ..Default::default()
                },
            }),
            conversation_average: RequestTiming {
                tokens_per_second_x10: Some(500),
                generation_tokens_per_second_x10: Some(789),
                ..Default::default()
            },
            lanes: Default::default(),
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(260.0, 160.0))
            .build_ui(|ui| {
                ui.style_mut().interaction.tooltip_delay = 0.0;
                status_strip(
                    ui,
                    &cache,
                    &thread,
                    Some(&root),
                    Activity::default(),
                    StatusUsage {
                        usage: Some(&usage),
                        wall: None,
                        now: Instant::now(),
                    },
                );
            });
        harness.run();
        harness.get_by_label("TPS 45.6 tok/s (avg 78.9)").hover();
        harness.run();
        harness.get_by_label_contains("Generation: output speed after first token");
        harness.get_by_label_contains("Latest: 45.6 tok/s; average: 78.9 tok/s");
        assert!(harness.query_by_label_contains("Effective").is_none());
    }

    #[test]
    fn status_strip_falls_back_to_effective_without_the_estimate_mark() {
        use egui_kittest::{Harness, kittest::Queryable};
        let thread = ThreadId::new("thr").unwrap();
        let root = RunId::new("current").unwrap();
        let cache = cache(&[("current", None, "running")]);
        let usage = ThreadUsage {
            wall_ms: 0,
            running: false,
            thread: thread.clone(),
            total: Default::default(),
            conversation: Default::default(),
            current_root_latest: Some(RootTiming {
                run: root.clone(),
                latest: RequestTiming {
                    tokens_per_second_x10: Some(333),
                    ..Default::default()
                },
            }),
            conversation_average: RequestTiming {
                tokens_per_second_x10: Some(500),
                ..Default::default()
            },
            lanes: Default::default(),
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(260.0, 160.0))
            .build_ui(|ui| {
                ui.style_mut().interaction.tooltip_delay = 0.0;
                status_strip(
                    ui,
                    &cache,
                    &thread,
                    Some(&root),
                    Activity::default(),
                    StatusUsage {
                        usage: Some(&usage),
                        wall: None,
                        now: Instant::now(),
                    },
                );
            });
        harness.run();
        harness.get_by_label("TPS 33.3 tok/s (avg 50.0)").hover();
        harness.run();
        harness.get_by_label_contains("Latest: — tok/s; average: — tok/s");
        assert!(harness.query_by_label_contains("Effective").is_none());
    }

    // Given: a current root whose latest request read 150 of 200 input tokens from the cache,
    //        and a conversation ledger of 30 of 100
    // When: the status strip is drawn, and again with the latest of another root
    // Then: the cache metric is the latest request's rate with the cumulative counts in its
    //       hover; a latest of another root reads as a dash
    #[test]
    fn status_strip_shows_the_latest_requests_cache_rate_and_hovers_the_cumulative_counts() {
        let thread = ThreadId::new("thr").unwrap();
        let cache = cache(&[("old", None, "done"), ("current", None, "running")]);
        let usage = |latest_run: &str| ThreadUsage {
            wall_ms: 0,
            running: false,
            thread: thread.clone(),
            total: Default::default(),
            conversation: UsageValue {
                totals: UsageTotals {
                    input_tokens: 100,
                    cache_read_tokens: 30,
                    ..Default::default()
                },
                incomplete: false,
            },
            current_root_latest: Some(RootTiming {
                run: RunId::new(latest_run).unwrap(),
                latest: RequestTiming {
                    input_tokens: Some(200),
                    cache_read_tokens: Some(150),
                    ..Default::default()
                },
            }),
            conversation_average: Default::default(),
            lanes: Default::default(),
        };
        let root = RunId::new("current").unwrap();
        for (latest_run, shown) in [("current", "cache 75.0%"), ("old", "cache —")] {
            let usage = usage(latest_run);
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(260.0, 160.0))
                .build_ui(|ui| {
                    ui.style_mut().interaction.tooltip_delay = 0.0;
                    status_strip(
                        ui,
                        &cache,
                        &thread,
                        Some(&root),
                        Activity::default(),
                        StatusUsage {
                            usage: Some(&usage),
                            wall: None,
                            now: Instant::now(),
                        },
                    );
                });
            harness.run();
            harness.get_by_label(shown).hover();
            harness.run();
            harness.get_by_label_contains("Cumulative cached / all input tokens: 30 / 100");
        }
    }

    fn of(cache: &Cache, root: Option<&str>) -> Activity {
        let root = root.map(|root| RunId::new(root).unwrap());
        activity(cache, &ThreadId::new("thr").unwrap(), root.as_ref())
    }

    #[test]
    fn a_cancelled_root_with_a_running_child_is_stopped() {
        let cache = cache(&[
            ("root", None, "cancelled"),
            ("child", Some("root"), "running"),
        ]);
        assert_eq!(
            of(&cache, None),
            Activity {
                root_active: false,
                stopped: true,
                running_children: 1,
                started: true,
                root_role: Some(RunRole::Worker),
            }
        );
    }

    #[test]
    fn only_an_active_root_offers_stop() {
        let waiting = cache(&[("root", None, "waiting_for_user")]);
        assert!(of(&waiting, None).root_active);
        // A finished root leaves its background subagents running, and nothing to stop.
        let done = cache(&[("root", None, "done"), ("child", Some("root"), "running")]);
        let activity = of(&done, None);
        assert!(!activity.root_active && !activity.stopped);
        assert_eq!(activity.running_children, 1);
    }

    // Given: an earlier cancelled root and the current root that finished, with a
    //        subagent of the current root still running
    // Then: the detail's root decides, so the thread is not stopped; without the
    //       detail neither root is the current one
    #[test]
    fn the_detail_root_is_the_current_root() {
        let cache = cache(&[
            ("old", None, "cancelled"),
            ("new", None, "done"),
            ("child", Some("new"), "running"),
        ]);
        assert!(!of(&cache, Some("new")).stopped);
        assert!(!of(&cache, None).stopped);
        let mut cancelled = cache.clone();
        cancelled.runs.get_mut("new").unwrap().phase = RunPhase::Cancelled;
        assert!(of(&cancelled, Some("new")).stopped);
    }

    // Given: the current root "new" was stopped, an earlier root's subagent still
    //        runs, and so do the current root's grandchild and a stale child of it
    //        that finished
    // Then: only the current root's live descendants count, as the core stops those
    //       alone; with none left the thread is not offered Stop subagents
    #[test]
    fn only_the_current_roots_live_descendants_count() {
        let mut runs = cache(&[
            ("old", None, "cancelled"),
            ("old-child", Some("old"), "running"),
            ("new", None, "cancelled"),
        ]);
        let other = of(&runs, Some("new"));
        assert_eq!((other.stopped, other.running_children), (false, 0));
        let mut own = cache(&[
            ("child", Some("new"), "done"),
            ("grandchild", Some("child"), "running"),
        ]);
        runs.runs.append(&mut own.runs);
        let own = of(&runs, Some("new"));
        assert_eq!((own.stopped, own.running_children), (true, 1));
    }

    fn stop_of(cache: &Cache, root: Option<&str>) -> Option<StopChat> {
        let root = root.map(|root| RunId::new(root).unwrap());
        stop_chat(cache, &ThreadId::new("thr").unwrap(), root.as_ref())
    }

    fn subagents(ids: &[&str]) -> ObservedStop {
        ObservedStop::Subagents {
            live_descendants: ids.iter().map(|id| RunId::new(*id).unwrap()).collect(),
        }
    }

    // Given: the current root is active, with a child and a grandchild running
    // Then: the Stop shown names that root and stops it alone; a stopped root with the same
    //       descendants names every live one, grandchildren included, and not the root
    #[test]
    fn the_stop_shown_names_the_root_and_the_scope_it_stops() {
        let mut runs = cache(&[
            ("root", None, "running"),
            ("child", Some("root"), "running"),
            ("grandchild", Some("child"), "waiting_for_user"),
            ("finished", Some("root"), "done"),
        ]);
        let shown = stop_of(&runs, None).unwrap();
        assert_eq!(shown.expected_root.as_str(), "root");
        assert_eq!(shown.expected, ObservedStop::RootOnly);
        runs.runs.get_mut("root").unwrap().phase = RunPhase::Cancelled;
        let shown = stop_of(&runs, None).unwrap();
        assert_eq!(shown.expected, subagents(&["child", "grandchild"]));
        assert!(shown.validate().is_ok());
        assert_eq!(of(&runs, None).running_children, 2);
    }

    // Given: a root that failed after an automatic restart, one that failed plainly, one that
    //        was restarted automatically and is done, and a subagent that failed after one
    // Then: only the first offers the Stop of an automatic restart, naming the execution the core
    //       reported; the others offer none, and the strip says so only for the first
    #[test]
    fn only_a_root_that_failed_after_an_automatic_restart_offers_its_stop() {
        let execution = RunId::new("exec").unwrap();
        let mut runs = cache(&[("root", None, "failed"), ("child", Some("root"), "failed")]);
        let thread = ThreadId::new("thr").unwrap();
        assert!(stop_of(&runs, None).is_none());
        assert_eq!(
            status_label(&runs, &thread, None, Some(ThreadRunPhase::Error)),
            "Failed"
        );
        runs.runs.get_mut("root").unwrap().automatic_wake_failure = Some(execution.clone());
        runs.runs.get_mut("child").unwrap().automatic_wake_failure = Some(execution.clone());
        let shown = stop_of(&runs, None).unwrap();
        assert_eq!(shown.expected_root.as_str(), "root");
        assert_eq!(
            shown.expected,
            ObservedStop::AutomaticWakeFailure {
                execution: execution.clone()
            }
        );
        assert!(shown.validate().is_ok());
        assert_eq!(
            status_label(&runs, &thread, None, Some(ThreadRunPhase::Error)),
            "Failed · restarted automatically"
        );
        assert_eq!(stop_run_label(&shown), "Stop run");
        assert_eq!(auto_restart_failure(&runs.runs["child"]), None);
        runs.runs.get_mut("root").unwrap().phase = RunPhase::Done;
        assert!(stop_of(&runs, None).is_none());
    }

    // Given: another root of the thread is active while the current root finished, or a root
    //        the cache cannot name, or a stopped root without live subagents
    // Then: no Stop is offered, so neither the buttons nor Escape send one
    #[test]
    fn no_stop_is_shown_for_a_root_that_cannot_be_named_or_has_nothing_to_stop() {
        let finished = cache(&[("old", None, "running"), ("new", None, "done")]);
        assert!(stop_of(&finished, Some("new")).is_none());
        let unnamed = cache(&[("a", None, "running"), ("b", None, "running")]);
        assert!(stop_of(&unnamed, None).is_none());
        assert!(stop_of(&unnamed, Some("b")).is_some());
        let alone = cache(&[("root", None, "cancelled"), ("child", Some("root"), "done")]);
        assert!(stop_of(&alone, None).is_none());
        assert!(stop_of(&Cache::default(), None).is_none());
    }

    // Given: the current root was stopped; an earlier root's subagent runs too
    // Then: the shown set holds only the current root's descendants, whatever the cache order
    #[test]
    fn the_shown_set_is_the_current_roots_alone_and_sorted() {
        let runs = cache(&[
            ("old", None, "cancelled"),
            ("old-child", Some("old"), "running"),
            ("new", None, "cancelled"),
            ("z", Some("new"), "running"),
            ("a", Some("new"), "running"),
        ]);
        assert_eq!(
            stop_of(&runs, Some("new")).unwrap().expected,
            subagents(&["a", "z"])
        );
    }

    // Given: more live subagents than one Stop can name
    // Then: nothing is truncated; no Stop is shown
    #[test]
    fn a_set_too_large_to_send_whole_offers_no_stop() {
        let names: Vec<String> = (0..=MAX_STOP_DESCENDANTS)
            .map(|n| format!("child-{n}"))
            .collect();
        let mut runs = vec![("root", None, "cancelled")];
        runs.extend(
            names
                .iter()
                .map(|name| (name.as_str(), Some("root"), "running")),
        );
        assert!(stop_of(&cache(&runs), None).is_none());
    }

    fn strip(
        cache: &Cache,
        width: f32,
        activity: Activity,
        wall: Option<WallSample>,
        now: Instant,
    ) -> Harness<'static> {
        let thread = ThreadId::new("thr").unwrap();
        let cache = cache.clone();
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(width, 120.0))
            .build_ui(move |ui| {
                ui.style_mut().interaction.tooltip_delay = 0.0;
                status_strip(
                    ui,
                    &cache,
                    &thread,
                    None,
                    activity,
                    StatusUsage {
                        usage: None,
                        wall,
                        now,
                    },
                );
            });
        harness.run_steps(3);
        harness
    }

    // Given: the status line of a conversation the core has not seen, of one it has seen but
    //        has not answered usage for, and of one with a running wall time of 5 s taken 2 s ago
    // Then: the first reads `wall 0s`, the second `wall —`, the third `wall 7s` that stands
    //       still while the sample says it does not run and moves with the clock when it does
    #[test]
    fn status_strip_tells_a_new_conversation_from_an_unanswered_one_and_runs_a_running_wall_time() {
        let now = Instant::now();
        let new = cache(&[("current", None, "running")]);
        strip(&new, 400.0, Activity::default(), None, now).get_by_label("wall 0s");

        let mut known = new.clone();
        known.threads.insert(
            "thr".into(),
            serde_json::from_value(serde_json::json!({
                "id": "thr", "project": "project", "title": "",
                "state": "idle", "updated_at": "1", "revision": "1",
            }))
            .unwrap(),
        );
        strip(&known, 400.0, Activity::default(), None, now).get_by_label("wall —");

        let taken = now;
        let later = now + std::time::Duration::from_secs(2);
        let running = WallSample::new(5_000, true, taken);
        strip(&known, 400.0, Activity::default(), Some(running), later).get_by_label("wall 7s");
        let stopped = WallSample::new(5_000, false, taken);
        strip(&known, 400.0, Activity::default(), Some(stopped), later).get_by_label("wall 5s");
    }

    // Given: a status line whose ctx precedes the wall time, in a window too narrow for the row
    // Then: the wall time comes right after ctx in reading order, wraps inside the window and
    //       hovers as Wall time
    #[test]
    fn status_strip_puts_wall_time_after_ctx_and_wraps_it_in_a_narrow_window() {
        let now = Instant::now();
        let mut cache = cache(&[("current", None, "running")]);
        cache.runs.get_mut("current").unwrap().context = Some(RunContextUsage {
            used_tokens: 3_000,
            window_tokens: 12_000,
        });
        let wall = Some(WallSample::new(65_000, false, now));
        for width in [900.0, 130.0] {
            let mut harness = strip(&cache, width, Activity::default(), wall, now);
            let ctx = harness.get_by_label("ctx 25%").rect();
            let shown = harness.get_by_label("wall 1m 5s").rect();
            assert!(shown.max.x <= width + 1.0, "{shown:?} fits {width}");
            let same_row = (ctx.center().y - shown.center().y).abs() < 4.0;
            assert!(
                (same_row && ctx.max.x <= shown.min.x) || shown.min.y >= ctx.max.y - 1.0,
                "{shown:?} follows {ctx:?}"
            );
            harness.get_by_label("wall 1m 5s").hover();
            harness.run();
            harness.get_by_label_contains("Wall time");
        }
    }

    // Given: a thread whose current root was stopped while two subagents still run
    // Then: the status line no longer counts them (the composer's Stop agents carries the count)
    #[test]
    fn running_subagents_have_no_count_label_in_the_status_line() {
        let now = Instant::now();
        let cache = cache(&[("current", None, "cancelled")]);
        for running_children in [1, 2] {
            let activity = Activity {
                stopped: true,
                running_children,
                ..Activity::default()
            };
            let harness = strip(&cache, 600.0, activity, None, now);
            assert!(harness.query_by_label_contains("subagent").is_none());
            assert!(harness.query_by_label_contains("running").is_none());
        }
    }

    fn question(id: &str, thread: &str, target: serde_json::Value, answered: bool) -> QuestionView {
        question_from(id, thread, &format!("run-{thread}"), target, answered)
    }

    /// A question raised by `run`, a run of `thread` whose conversation root is `run-{thread}`.
    fn question_from(
        id: &str,
        thread: &str,
        run: &str,
        target: serde_json::Value,
        answered: bool,
    ) -> QuestionView {
        let mut value = serde_json::json!({
            "id": id,
            "requester": {"run": run, "thread": thread, "root_run": format!("run-{thread}")},
            "target": target,
            "management_revision": "1", "routing_revision": "1", "blocking": true,
            "group": {"id": format!("qgroup-{id}"), "title": id, "index": 0, "size": 1},
            "heading": id, "body": id, "options": [], "revision": "1",
            "sequence": "1",
            "raised_by": {"actor": "agent", "agent_run_id": run, "surface": "none"},
        });
        if answered {
            value["answer"] = serde_json::json!({"text": "ok"});
        }
        serde_json::from_value(value).unwrap()
    }

    fn thread_in(cache: &mut Cache, state: ThreadState) {
        cache.threads.insert(
            "thr".into(),
            ThreadSummary {
                archived: false,
                pinned: false,
                tree: None,
                id: ThreadId::new("thr").unwrap(),
                project: ProjectId::new("p").unwrap(),
                title: "thr".into(),
                state,
                lead_thread: None,
                branch_origin: None,
                lane: false,
                lane_delivery_scan_stalled: false,
                plan_progress: None,
                reminders: None,
                revision: workbench_protocol::wire::Revision(1),
                updated_at: workbench_protocol::wire::UnixMillis(1),
            },
        );
    }

    fn waits(cache: &mut Cache, run: &str, kind: Option<RunWaitingKind>) {
        let run = cache.runs.get_mut(run).unwrap();
        run.phase = RunPhase::WaitingForUser;
        run.waiting_kind = kind;
    }

    fn mark_of(cache: &Cache, root: Option<&str>) -> Option<ThreadRunPhase> {
        let thread = ThreadId::new("thr").unwrap();
        let root = root.map(|id| RunId::new(id).unwrap());
        let activity = activity(cache, &thread, root.as_ref());
        thread_phase(cache, &thread, root.as_ref(), activity)
    }

    // Given: a root that waits for a reason of each kind, or ended, with no other run
    // When: the thread's mark is chosen (the header and the strip below the composer use it)
    // Then: it is the root's own phase and reason: a moon for a finished turn, a question for
    //       a blocking one (whoever answers), a plain wait for any other
    #[test]
    fn a_thread_with_nothing_else_going_on_shows_its_roots_phase_and_reason() {
        let mut cache = cache(&[("root", None, "running")]);
        thread_in(&mut cache, ThreadState::Running);
        for (kind, expected) in [
            (Some(RunWaitingKind::TurnCompleted), ThreadRunPhase::Idle),
            (
                Some(RunWaitingKind::BlockingQuestions),
                ThreadRunPhase::Question,
            ),
            (None, ThreadRunPhase::Waiting),
        ] {
            waits(&mut cache, "root", kind);
            assert_eq!(mark_of(&cache, Some("root")), Some(expected), "{kind:?}");
        }
        for (phase, expected) in [
            (RunPhase::Done, ThreadRunPhase::Done),
            (RunPhase::Cancelled, ThreadRunPhase::Stopped),
            (RunPhase::Failed, ThreadRunPhase::Error),
        ] {
            cache.runs.get_mut("root").unwrap().phase = phase;
            assert_eq!(mark_of(&cache, Some("root")), Some(expected), "{phase:?}");
        }
    }

    // Given: a root that waits on its subagent (a `wait`, which names no reason) or that
    //        finished its turn while a subagent still works
    // When: the thread's mark is chosen
    // Then: the thread is running, as in the thread list, not Idle or a plain wait
    #[test]
    fn a_working_subagent_keeps_the_thread_running_whatever_the_root_waits_for() {
        let mut cache = cache(&[
            ("root", None, "running"),
            ("child", Some("root"), "running"),
        ]);
        thread_in(&mut cache, ThreadState::Running);
        for kind in [None, Some(RunWaitingKind::TurnCompleted)] {
            waits(&mut cache, "root", kind);
            assert_eq!(
                mark_of(&cache, Some("root")),
                Some(ThreadRunPhase::Running),
                "{kind:?}"
            );
        }
        cache.runs.get_mut("child").unwrap().phase = RunPhase::Done;
        assert_eq!(mark_of(&cache, Some("root")), Some(ThreadRunPhase::Idle));
    }

    // A pending approval of `run`, a run of thread `thr`.
    fn approval_of(run: &str) -> ApprovalView {
        serde_json::from_value(serde_json::json!({
            "id": format!("ap-{run}"), "core_epoch": "7", "revision": "1", "thread": "thr",
            "run": run, "tool_name": "shell", "summary": "cargo test",
            "summary_truncated": false, "input_bytes": "10", "state": "pending",
        }))
        .unwrap()
    }

    // Given: an idle root whose subagent asks the user a question, then an approval
    // When: the thread's mark is chosen
    // Then: the question is a bubble and the approval, which outranks it, a shield; a
    //       question for a lead, an answered one or one of another thread changes nothing
    #[test]
    fn a_question_or_an_approval_anywhere_in_the_thread_outranks_the_root() {
        let user = serde_json::json!({"type": "user"});
        let lead = serde_json::json!({"type": "lead", "payload": {"lead_thread": "lead", "lead_run": "run-lead"}});
        let mut cache = cache(&[("root", None, "running"), ("child", Some("root"), "done")]);
        thread_in(&mut cache, ThreadState::Idle);
        waits(&mut cache, "root", Some(RunWaitingKind::TurnCompleted));
        for other in [
            question_from("to-lead", "thr", "child", lead, false),
            question_from("answered", "thr", "child", user.clone(), true),
            question("elsewhere", "other", user.clone(), false),
        ] {
            cache.questions.insert(other.id.to_string(), other);
        }
        assert_eq!(mark_of(&cache, Some("root")), Some(ThreadRunPhase::Idle));
        let ask = question_from("ask", "thr", "child", user, false);
        cache.questions.insert(ask.id.to_string(), ask);
        assert_eq!(
            mark_of(&cache, Some("root")),
            Some(ThreadRunPhase::Question)
        );
        // The child's own pending approval is found from the cache, not from the thread's state.
        let approval = approval_of("child");
        cache.approvals.insert(approval.id.to_string(), approval);
        assert_eq!(
            mark_of(&cache, Some("root")),
            Some(ThreadRunPhase::Approval)
        );
        cache.approvals.clear();
        thread_in(&mut cache, ThreadState::WaitingForApproval);
        assert_eq!(
            mark_of(&cache, Some("root")),
            Some(ThreadRunPhase::Approval)
        );
        thread_in(&mut cache, ThreadState::Idle);
        // The thread's own state stands in until the question itself is read.
        cache.questions.clear();
        thread_in(&mut cache, ThreadState::WaitingForUser);
        assert_eq!(
            mark_of(&cache, Some("root")),
            Some(ThreadRunPhase::Question)
        );
    }

    // Given: the current root was stopped while a subagent runs
    // Then: Stopped outranks a question, as the strip has always said
    #[test]
    fn a_stopped_root_with_running_subagents_shows_stopped_first() {
        let mut cache = cache(&[
            ("root", None, "cancelled"),
            ("child", Some("root"), "running"),
        ]);
        thread_in(&mut cache, ThreadState::WaitingForUser);
        assert_eq!(mark_of(&cache, Some("root")), Some(ThreadRunPhase::Stopped));
    }

    // Given: no run, an unknown thread, and two roots with no current one named
    // Then: no mark: a conversation that never ran is not Idle, and an older root's phase is
    //       not picked for the thread
    #[test]
    fn no_run_or_an_unresolved_root_shows_no_mark() {
        let mut empty = Cache::default();
        assert_eq!(mark_of(&empty, None), None, "unknown thread");
        thread_in(&mut empty, ThreadState::Idle);
        assert_eq!(mark_of(&empty, None), None, "no run");
        let mut two = cache(&[("old", None, "done"), ("new", None, "running")]);
        thread_in(&mut two, ThreadState::Idle);
        waits(&mut two, "new", Some(RunWaitingKind::TurnCompleted));
        assert_eq!(mark_of(&two, None), None, "two roots, none current");
        assert_eq!(mark_of(&two, Some("new")), Some(ThreadRunPhase::Idle));
    }

    #[test]
    fn the_disabled_more_button_explains_itself_on_hover() {
        let cache = Cache::default();
        let thread = ThreadId::new("thr").unwrap();
        let mut drafts = BTreeMap::new();
        let attachments = BTreeMap::new();
        let new_conversations = BTreeMap::new();
        let sending = BTreeSet::new();
        let loading = BTreeMap::new();
        let branching = Branching::default();
        let io = ConversationIo {
            cache: &cache,
            held_transcript: None,
            connected: false,
            escalation: Default::default(),
            drafts: &mut drafts,
            attachment_drafts: &attachments,
            new_conversations: &new_conversations,
            awaiting_threads: &Default::default(),
            project_name: "p",
            sending: &sending,
            loading_attachments: &loading,
            link_base: None,
            root_model: None,
            thread_usage: None,
            thread_wall: None,
            now: Instant::now(),
            branching: &branching,
            web_outbox: &Default::default(),
            projection: 0,
            epoch: None,
            continue_outcomes: &Default::default(),
            syncing: false,
            sync_shown: false,
            frame_at: web_time::Instant::now(),
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(520.0, 160.0))
            .build_ui(|ui| {
                ui.style_mut().interaction.tooltip_delay = 0.0;
                let mut effects = Vec::new();
                ui.add_enabled_ui(io.connected, |ui| {
                    header(
                        ui,
                        &io,
                        &thread,
                        None,
                        Activity::default(),
                        None,
                        &mut effects,
                    );
                });
            });
        harness.run();
        assert!(harness.get_by_label("More").accesskit_node().is_disabled());
        harness.get_by_label("More").hover();
        harness.run_steps(6);
        assert!(
            harness
                .query_all_by_role_and_label(egui::accesskit::Role::Label, "More")
                .next()
                .is_some()
        );

        if let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") {
            let mut path = std::path::PathBuf::from(path);
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            path.set_file_name(format!("{stem}-issue-1563-more-disabled-tooltip.png"));
            harness.render().unwrap().save(path).unwrap();
        }
    }

    // Given: a Continue refusal recorded for this thread, and one for another thread
    // When: the header is drawn with no root working, and with one working
    // Then: this thread's reason is shown, worded as the last one and only while nothing works;
    //       the other thread's reason is never shown
    #[test]
    fn the_header_shows_the_last_continue_refusal_of_its_own_thread_while_nothing_works() {
        let cache = Cache::default();
        let thread = ThreadId::new("thr").unwrap();
        let attachments = BTreeMap::new();
        let new_conversations = BTreeMap::new();
        let sending = BTreeSet::new();
        let loading = BTreeMap::new();
        let branching = Branching::default();
        for (refused, root_active, shown) in [
            ("thr", false, true),
            ("other", false, false),
            ("thr", true, false),
        ] {
            let mut drafts = BTreeMap::new();
            let outcomes = BTreeMap::from([(
                refused.to_owned(),
                (1, Some("SDK session ended".to_owned())),
            )]);
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(640.0, 200.0))
                .build_ui(|ui| {
                    let io = ConversationIo {
                        cache: &cache,
                        held_transcript: None,
                        connected: true,
                        escalation: Default::default(),
                        drafts: &mut drafts,
                        attachment_drafts: &attachments,
                        new_conversations: &new_conversations,
                        awaiting_threads: &Default::default(),
                        project_name: "p",
                        sending: &sending,
                        loading_attachments: &loading,
                        link_base: None,
                        root_model: None,
                        thread_usage: None,
                        thread_wall: None,
                        now: Instant::now(),
                        branching: &branching,
                        web_outbox: &Default::default(),
                        projection: 0,
                        epoch: None,
                        continue_outcomes: &outcomes,
                        syncing: false,
                        sync_shown: false,
                        frame_at: web_time::Instant::now(),
                    };
                    let activity = Activity {
                        root_active,
                        ..Default::default()
                    };
                    header(ui, &io, &thread, None, activity, None, &mut Vec::new());
                });
            harness.run();
            let notice = harness
                .query_by_label("Last Continue was refused: SDK session ended")
                .is_some();
            assert_eq!(notice, shown, "{refused} {root_active}");
        }
    }

    // Given: an idle root whose subagent (a real child run of the root) asks the user a
    //        question, then has an approval pending
    // When: the header and the strip below the composer are drawn
    // Then: both show the same mark, named by its own words: a bubble for the question and a
    //       shield for the approval (which outranks it), and Needs you in the strip
    #[test]
    fn the_header_and_the_strip_both_mark_a_childs_question_and_approval() {
        use crate::theme::tokens::{APPROVAL_HINT, QUESTION_HINT};
        let thread = ThreadId::new("thr").unwrap();
        let root = RunId::new("root").unwrap();
        for (approval, hint, other) in [
            (false, QUESTION_HINT, APPROVAL_HINT),
            (true, APPROVAL_HINT, QUESTION_HINT),
        ] {
            let mut cache = cache(&[("root", None, "running"), ("child", Some("root"), "done")]);
            thread_in(&mut cache, ThreadState::Idle);
            waits(&mut cache, "root", Some(RunWaitingKind::TurnCompleted));
            let ask = question_from(
                "ask",
                "thr",
                "child",
                serde_json::json!({"type": "user"}),
                false,
            );
            cache.questions.insert(ask.id.to_string(), ask);
            if approval {
                let pending = approval_of("child");
                cache.approvals.insert(pending.id.to_string(), pending);
            }
            let mut drafts = BTreeMap::new();
            let attachments = BTreeMap::new();
            let new_conversations = BTreeMap::new();
            let sending = BTreeSet::new();
            let loading = BTreeMap::new();
            let branching = Branching::default();
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(520.0, 200.0))
                .build_ui(|ui| {
                    let io = ConversationIo {
                        cache: &cache,
                        held_transcript: None,
                        connected: true,
                        escalation: Default::default(),
                        drafts: &mut drafts,
                        attachment_drafts: &attachments,
                        new_conversations: &new_conversations,
                        awaiting_threads: &Default::default(),
                        project_name: "p",
                        sending: &sending,
                        loading_attachments: &loading,
                        link_base: None,
                        root_model: None,
                        thread_usage: None,
                        thread_wall: None,
                        now: Instant::now(),
                        branching: &branching,
                        web_outbox: &Default::default(),
                        projection: 0,
                        epoch: None,
                        continue_outcomes: &Default::default(),
                        syncing: false,
                        sync_shown: false,
                        frame_at: web_time::Instant::now(),
                    };
                    let activity = activity(&cache, &thread, Some(&root));
                    let mut effects = Vec::new();
                    header(
                        ui,
                        &io,
                        &thread,
                        Some(&root),
                        activity,
                        stop_chat(&cache, &thread, Some(&root)).as_ref(),
                        &mut effects,
                    );
                    let shown = StatusUsage {
                        usage: None,
                        wall: None,
                        now: Instant::now(),
                    };
                    status_strip(ui, &cache, &thread, Some(&root), activity, shown);
                });
            harness.run();
            assert_eq!(harness.query_all_by_label(hint).count(), 2, "{hint}");
            assert_eq!(harness.query_all_by_label(other).count(), 0, "{hint}");
            harness.get_by_label("Needs you");
        }
    }

    // Given: a root that finished its turn, drawn in the strip below the composer
    // When: the strip is drawn
    // Then: it says Idle beside the moon, and a question says Needs you
    #[test]
    fn the_strip_names_what_the_mark_shows() {
        let thread = ThreadId::new("thr").unwrap();
        for (kind, label) in [
            (RunWaitingKind::TurnCompleted, "Idle"),
            (RunWaitingKind::BlockingQuestions, "Needs you"),
        ] {
            let mut cache = cache(&[("root", None, "running")]);
            thread_in(&mut cache, ThreadState::Running);
            waits(&mut cache, "root", Some(kind));
            let root = RunId::new("root").unwrap();
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(260.0, 160.0))
                .build_ui(|ui| {
                    let shown = StatusUsage {
                        usage: None,
                        wall: None,
                        now: Instant::now(),
                    };
                    status_strip(ui, &cache, &thread, Some(&root), Activity::default(), shown);
                });
            harness.run();
            harness.get_by_label(label);
        }
    }

    // Given: a lane question the person can answer, and an answered one
    // Then: only the open question for the person is offered, on the lane's thread
    #[test]
    fn only_questions_for_the_person_are_offered() {
        let mut cache = Cache::default();
        for question in [
            question(
                "answered",
                "lane",
                serde_json::json!({"type": "user"}),
                true,
            ),
            question("mine", "lane", serde_json::json!({"type": "user"}), false),
        ] {
            cache.questions.insert(question.id.to_string(), question);
        }
        let lane = ThreadId::new("lane").unwrap();
        let other = ThreadId::new("other").unwrap();
        let offered: Vec<_> = questions::open_groups(&cache, &lane)
            .iter()
            .flat_map(|g| g.members.iter().map(|q| q.id.to_string()))
            .collect();
        assert_eq!(offered, ["mine"]);
        assert!(questions::open_groups(&cache, &other).is_empty());
    }
}
