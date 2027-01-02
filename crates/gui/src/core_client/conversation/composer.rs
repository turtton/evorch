//! The composer at the bottom of the conversation, laid out and keyed as the embedded
//! workbench's: slash command and `@` file completions above the role and model
//! selectors, the attached files as chips, and the input with the attach "+" on its
//! left and Stop, Queue and Send on its right.
use std::collections::BTreeMap;

use egui::Ui;
use workbench_protocol::namespaces::execution::AskBtw;

use workbench_protocol::namespaces::{ConversationCommand, ExecutionCommand};
use workbench_protocol::{commands::*, ids::*};

use super::compact_lane::{self, budget};
use super::primary_action::{self, Primary};
use super::skills::{self, SkillSend};
use super::slash::{self, Ctx, OFFERED, Outcome};
use super::{
    Activity, ConversationIo, ConversationPane, HeldSend, Presence, continue_action, stop_action,
    stop_target,
};
use crate::attachments::Intake;
use crate::composer_input::slash::{ComposerInput, parse_input};
use crate::composer_input::{CompletionItem, mention_query};
use crate::core_client::Draft;
use crate::core_client::click_ops::{self, Kind, Target};
use crate::core_client::connection::Action;
use crate::core_client::features::Navigation;
use crate::core_client::shell::Effect;
use crate::core_client::web_shell::outbox::{Outbox, Place};
use crate::panes::attachment_widgets::{
    AttachmentRowStatus, AttachmentRowView, attach_plus_button, attachment_chips, preparing,
    retry_upload_button,
};
use crate::panes::completion_widgets::{completion_keys, completion_list};
use crate::panes::core_model_picker::PickerAvailability;
use crate::panes::transcript_widgets::ime_composing;
use crate::theme::icons;
use crate::theme::tokens::*;
use crate::theme::widgets::{
    compact_controls, ghost_hover, status_lines_keeping_room, surface_frame,
};

use crate::core_client::web_shell::dom as web_dom;

/// The page's elements of the composer: the text input, and the buttons that stay pressed without
/// taking the keyboard from it.
const INPUT_KEY: &str = "composer";
const SEND_KEY: &str = "composer-send";
const PASTE_KEY: &str = "composer-paste";
const WEB_HINT: &str = "Message  (Ctrl+Enter: send)";

/// Locks the page's elements of the composer the moment a message goes out: the next frame comes
/// after the events the browser delivers meanwhile, which must not edit or send anything.
pub(in crate::core_client) fn hold_web_composer() {
    web_dom::hold(INPUT_KEY, SEND_KEY, PASTE_KEY);
}

fn web_edit(thread: &ThreadId, draft: &mut Draft) {
    crate::core_client::web_shell::drafts::edited(thread, &draft.text);
    draft.revision += 1;
    if draft.text.is_empty() {
        draft.reattach = Default::default();
    }
}

const MAX_NOTICES: usize = 20;
const BTW_BUSY: &str = "A side question is still being answered. Close it or wait for its answer.";
const RUN_STARTED: &str =
    "Sent /run: a Worker starts in a new thread of this project, listed with its threads.";
const WAITING_FOR_SKILLS: &str =
    "Reading the project's skills for the @mentions. Send again in a moment.";
const TOO_MANY_SKILLS: &str = "A message can name at most 32 skills.";
const SKILLS_UNLISTED: &str =
    "The skill list could not be read, so the @mentions were sent as plain text.";

impl ConversationPane {
    /// The browser can defer a paint after an input event. Read the pending edit for the
    /// thread that actually owned the field, before the screen follows a new route. A field
    /// locked for a send holds no edit of the draft.
    pub(in crate::core_client) fn flush_web_composer(
        &self,
        ctx: &egui::Context,
        drafts: &mut BTreeMap<String, Draft>,
        outbox: &Outbox,
    ) {
        if let Some(thread) = &self.web_composer_thread
            && super::locked_text(self.held.as_ref(), outbox, thread).is_none()
        {
            read_web_edit(drafts, thread, |current| {
                web_dom::sync_text(ctx, INPUT_KEY, current)
            });
        }
    }

    /// Before egui reads the input of a frame, while the composer has focus: Tab and
    /// Shift+Tab go to the completions instead of moving focus, and an empty paste
    /// (the platform's image paste) or dropped files become attachments of the
    /// selected thread. An empty paste is never text, so it is always dropped.
    pub fn capture_input(
        &mut self,
        raw: &mut egui::RawInput,
        project: Option<&ProjectId>,
        thread: Option<&ThreadId>,
    ) {
        let paste = |raw: &egui::RawInput, empty: bool| {
            raw.events
                .iter()
                .any(|event| matches!(event, egui::Event::Paste(text) if text.is_empty() == empty))
        };
        let image_paste = paste(raw, true) && !paste(raw, false);
        raw.events
            .retain(|event| !matches!(event, egui::Event::Paste(text) if text.is_empty()));
        if !self.completion.focused {
            return;
        }
        if let (Some(project), Some(thread)) = (project, thread) {
            if image_paste {
                self.intakes
                    .push((project.clone(), thread.clone(), Intake::Clipboard));
            }
            if !raw.dropped_files.is_empty() {
                let files = std::mem::take(&mut raw.dropped_files)
                    .into_iter()
                    .map(|file| file.path().to_path_buf())
                    .collect();
                self.intakes
                    .push((project.clone(), thread.clone(), Intake::Files(files)));
            }
        }
        let tabs = &mut self.completion.tab_presses;
        raw.events.retain(|event| match event {
            egui::Event::Key {
                key: egui::Key::Tab,
                pressed,
                repeat,
                modifiers,
                ..
            } if modifiers.is_none() || modifiers.shift_only() => {
                if *pressed && !repeat {
                    tabs.push(modifiers.shift);
                }
                false
            }
            egui::Event::Text(text) | egui::Event::Ime(egui::ImeEvent::Commit(text))
                if text == "\t" =>
            {
                false
            }
            _ => true,
        });
    }

    pub fn set_mention_scope(&mut self, roots: &crate::core_client::local::LocalRoots) {
        self.mentions.set_scope(roots);
    }

    /// Blocks until an `@` index build in flight has landed.
    #[cfg(test)]
    pub(crate) fn wait_mentions(&mut self) {
        self.mentions.wait();
    }

    /// Puts the cursor in the composer the next time it is drawn.
    pub(in crate::core_client) fn request_composer_focus(&mut self) {
        self.completion.focus_requested = true;
    }

    /// A selection change a slash command asked for, for the dock pass to apply.
    pub fn take_navigation(&mut self) -> Option<Navigation> {
        self.navigation.take()
    }

    /// Before the dock draws: only a composer drawn in this frame claims Tab, drops and
    /// pastes in the next hook, as the embedded workbench clears its focus before it
    /// renders. A hidden one must not keep claiming them.
    pub fn begin_frame(&mut self) {
        self.was_focused = std::mem::take(&mut self.completion.focused);
    }

    /// After the dock pass: Tab presses only apply to the frame they were captured for.
    pub fn end_frame(&mut self) {
        self.completion.tab_presses.clear();
    }

    /// Files arriving while the thread's message is being sent are refused: the core's
    /// reply clears the thread's pending files, so they would be lost. So are those that
    /// arrive while the cut on screen is being replaced: reading them would end in an upload
    /// after the replacement that nobody asked for then.
    pub(super) fn submit_intakes(
        &mut self,
        ctx: &egui::Context,
        (sending, syncing): (&std::collections::BTreeSet<String>, bool),
        effects: &mut Vec<Effect>,
    ) {
        for (project, thread, intake) in std::mem::take(&mut self.intakes) {
            if syncing {
                effects.push(Effect::Status(
                    crate::core_client::NOT_SENT_SYNCING.to_owned(),
                ));
                continue;
            }
            if sending.contains(thread.as_str()) {
                effects.push(Effect::Status(
                    crate::core_client::WAIT_FOR_SEND_TO_ATTACH.to_owned(),
                ));
                continue;
            }
            match self.attachment_io.submit(thread.as_str(), intake, ctx) {
                Ok(request) => effects.push(Effect::AttachRequested {
                    request,
                    project,
                    thread,
                }),
                Err(error) => effects.push(Effect::Status(error)),
            }
        }
    }

    pub(super) fn notice(&mut self, thread: &ThreadId, text: String) {
        let notices = self.notices.entry(thread.to_string()).or_default();
        notices.push(text);
        if notices.len() > MAX_NOTICES {
            notices.remove(0);
        }
    }
}

fn read_web_edit(
    drafts: &mut BTreeMap<String, Draft>,
    thread: &ThreadId,
    read: impl FnOnce(&str) -> Option<String>,
) {
    let current = drafts.get(thread.as_str()).map_or("", |draft| &draft.text);
    if let Some(text) = read(current) {
        let draft = drafts.entry(thread.to_string()).or_default();
        draft.text = text;
        web_edit(thread, draft);
    }
}

pub(super) struct ComposerOptions<'a> {
    pub activity: Activity,
    pub reminders: Option<&'a crate::core_client::reminders::Model>,
    pub stop: Option<&'a StopChat>,
    pub compact_space: Option<CompactSpace>,
}

#[derive(Clone, Copy)]
pub(super) struct CompactSpace {
    /// Room for the composer frame and status, independent of the cached panel height.
    pub height: f32,
    pub preferred_question_room: f32,
    pub lane: bool,
    pub find_room: f32,
}

pub(super) struct CompactRoom {
    pub status: f32,
    pub lane_summary: bool,
    pub lane_question_row: bool,
}

fn readable_lane_input(ui: &Ui, rect: egui::Rect, min_height: f32) -> bool {
    let shown = rect.intersect(ui.clip_rect());
    ui.is_visible()
        && shown.width() >= budget::MIN_INLINE_INPUT
        && shown.height() + 0.25 >= min_height
        // Match the page field's visibility: a canvas popup can cover it even
        // when the rectangle is inside the viewport.
        && [shown.center(), shown.left_top(), shown.right_bottom()]
            .into_iter()
            .all(|point| {
                ui.ctx().layer_id_at(point).is_none_or(|layer| {
                    layer == ui.layer_id() || layer.order < ui.layer_id().order
                })
            })
}

/// Returns the vertical space left for status in a compact conversation.
pub(super) fn composer(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    io: &mut ConversationIo<'_>,
    project: &ProjectId,
    thread: &ThreadId,
    options: ComposerOptions<'_>,
    effects: &mut Vec<Effect>,
) -> Option<CompactRoom> {
    let ComposerOptions {
        activity,
        reminders,
        stop,
        compact_space,
    } = options;
    if pane.completion_thread.as_ref() != Some(thread) {
        pane.completion_thread = Some(thread.clone());
        pane.completion.dismissed_for = None;
        pane.completion.selected = 0;
    }
    // The words a locked composer shows: those of the message on its way. An existing thread
    // leaves them out while its row or its queue line draws them; the screen of a new
    // conversation has neither.
    let lock_text = super::locked_text(pane.held.as_ref(), io.web_outbox, thread).map(|lock| {
        let drawn_elsewhere = io.new_conversations.get(project) != Some(thread)
            && lock.submission.is_some_and(|submission| {
                matches!(
                    super::body_place::place(io, thread, submission),
                    Place::Row | Place::Queue
                )
            });
        if drawn_elsewhere {
            String::new()
        } else {
            lock.text.to_owned()
        }
    });
    let locked = lock_text.is_some();
    // A draft this browser kept (plan v3 §2.3) comes back the first time the thread's composer is
    // drawn with no words of its own.
    if crate::core_client::web_shell::is_web(ui.ctx()) {
        if pane.web_composer_thread.as_ref() != Some(thread)
            && web_dom::available(ui.ctx())
            && let Some(previous) = pane.web_composer_thread.replace(thread.clone())
        {
            if super::locked_text(pane.held.as_ref(), io.web_outbox, &previous).is_some() {
                // The element and what was pending on it still go.
                web_dom::release_field(ui.ctx(), INPUT_KEY, SEND_KEY, "");
            } else {
                read_web_edit(io.drafts, &previous, |current| {
                    web_dom::release_field(ui.ctx(), INPUT_KEY, SEND_KEY, current)
                });
            }
        }
        let current = io
            .drafts
            .get(thread.as_str())
            .map_or("", |draft| draft.text.as_str());
        if !locked
            && let Some(saved) =
                crate::core_client::web_shell::drafts::take_saved(ui.ctx(), thread, current)
        {
            let draft = io.drafts.entry(thread.to_string()).or_default();
            draft.text = saved;
            draft.revision += 1;
        }
    }
    let lane = compact_space.is_some_and(|space| space.lane);
    let full_editor = if crate::core_client::web_shell::is_web(ui.ctx())
        && io
            .cache
            .threads
            .get(thread.as_str())
            .is_some_and(|view| view.lane)
    {
        let key = format!("full-composer:{}", thread.as_str());
        // A sheet closed during a send is dropped. One closed while only the connection is
        // down waits for it.
        if (locked || ui.is_enabled())
            && let Some((closed, crate::core_client::web_shell::sheet::Outcome::Done(value))) =
                crate::core_client::web_shell::take_closed(ui.ctx(), &key)
            && closed == key
            && !locked
        {
            let draft = io.drafts.entry(thread.to_string()).or_default();
            if draft.text != value {
                draft.text = value;
                web_edit(thread, draft);
            }
        }
        Some(key)
    } else {
        None
    };
    // One id for the input wherever the composer is drawn (a new conversation's screen and
    // a thread's differ in their ui hierarchy), so the focus and the cursor survive the
    // new conversation becoming the thread.
    let input_id = egui::Id::unique("core-client-composer-input");
    // The page's field is as high as the controls beside it.
    let min_input = if crate::core_client::web_shell::is_web(ui.ctx()) {
        WEB_CONTROL
    } else {
        COMPOSER_MIN_HEIGHT - 2.0 * COMPOSER_INPUT_PAD.1
    };
    // Wrapped rows are only known after layout, so the viewport follows the
    // last measured document height and the pass is redone when it changes.
    let measured_id = input_id.with("wanted-height");
    let stored = ui
        .data(|data| data.get_temp::<f32>(measured_id))
        .unwrap_or_else(|| {
            let text = lock_text.as_deref().unwrap_or_else(|| {
                io.drafts
                    .get(thread.as_str())
                    .map_or("", |d| d.text.as_str())
            });
            let rows = text.split('\n').count().max(1);
            rows as f32 * ui.text_style_height(&egui::TextStyle::Body) + 2.0 * COMPOSER_INPUT_PAD.1
        })
        .clamp(min_input, COMPOSER_MAX_HEIGHT);
    // The scroll area compares the content it laid out, with both ends rounded to the
    // nearest physical pixel, against the viewport's height rounded up to whole points,
    // and reserves its 6 pt bar when the content is taller. A viewport taken from the
    // unrounded text height can be a fraction of a pixel short at a fractional scale, so
    // the viewport is rounded up to a physical pixel at each use: the stored height
    // stays in points, and a scale change or the first estimate needs no special case.
    // The rounding can step over the cap by up to a pixel, so the cap is applied again
    // after it; a draft that long scrolls in the viewport either way.
    let pixel = ui.pixels_per_point();
    let cap = if lane {
        let rows = if super::compact_lane::keyboard_visible() {
            3.0
        } else {
            4.0
        };
        web_dom::composer_field_height(rows)
    } else {
        COMPOSER_MAX_HEIGHT
    };
    let wanted = ((stored * pixel).ceil() / pixel).min(cap);
    let mut measured = stored;
    // A finger needs the room above and below the controls that a pointer does not.
    let frame = surface_frame(palette().SURFACE_RAISED)
        .corner_radius(R_XL)
        .inner_margin(egui::vec2(
            SP_2,
            if crate::core_client::web_shell::is_web(ui.ctx()) {
                6.0
            } else {
                SP_1
            },
        ));
    let frame_margin = frame.total_margin().sum().y;
    let mut question_room = 0.0;
    let mut lane_summary = false;
    let frame = frame.show(ui, |ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(SP_1, 2.0);
            // What is off for a send does not fade. A disconnected pane is dimmed by its
            // parent all the same.
            if locked {
                ui.visuals_mut().disabled_alpha = 1.0;
            }
            let ime_id = input_id.with("ime-composing");
            let ime = ime_composing(ui, ime_id);
            // Escape clears egui's focus before the frame, so it is matched
            // against the focus the editor held at the end of the last one.
            let was_focused = pane.was_focused;
            let focused = ui.memory(|memory| memory.has_focus(input_id));
            let items = if locked {
                Vec::new()
            } else {
                completions(ui, pane, io, thread, ime, focused)
            };
            if std::mem::take(&mut pane.skills.refresh_wanted) {
                effects.push(Effect::RefreshSkills(project.clone()));
            }
            // As in the embedded workbench, open completions hide the working
            // root's Stop and Queue; Stop subagents stays.
            let completing = !items.is_empty();
            let stops_subagents =
                stop.is_some_and(|stop| matches!(stop.expected, ObservedStop::Subagents { .. }));
            let can_stop = stop.is_some() && (stops_subagents || !completing);
            let picker = PickerAvailability {
                enabled: !pane.model_saving
                    && !locked
                    && !io.sending.contains(thread.as_str())
                    && io.connected
                    && !io.sync_shown,
                suggest_effort: io.new_conversations.get(project) == Some(thread)
                    && !io.cache.threads.contains_key(thread.as_str())
                    && !activity.started,
                progress: pane.model_press.progress,
            };
            // The core takes the role when the root run starts and no switch after
            // it, so the button shows that run's role (the composer's own while
            // the current root is not known) and waits for a new conversation.
            let presence = io.presence(thread.as_str());
            let exists = presence != Presence::New;
            let web = crate::core_client::web_shell::is_web(ui.ctx());
            // The Web has no sandbox review shield: it is the desktop's.
            let shield = super::review::shield_view(pane, io, thread, exists);
            let mut shield_pressed = false;
            let role = activity.role(pane.composer_role);
            let can_switch_role = !locked && !activity.started && presence != Presence::Accepted;
            // Hints about what Send will do belong with the input, not with the scrollable
            // settings. Their full wrapped height takes priority on a very short viewport.
            let top = ui.cursor().top();
            // Above the input row, so that a line appearing does not move the button.
            click_ops::lines(
                ui,
                &[
                    Target::Stop(thread.clone()),
                    Target::Continue(thread.clone()),
                ],
            );
            let lines = pane.model_press.lines.iter().map(String::as_str);
            let place = egui::Id::unique(("model-lines", thread.as_str()));
            let waits = pane.model_press.progress.is_some();
            status_lines_keeping_room(ui, place, lines, waits);
            if compact_space.is_some() {
                super::queue::reattach_hint(ui, io, thread);
            }
            if lane {
                attachments(ui, io, project, thread, locked, effects);
            }
            let fixed = ui.cursor().top() - top;
            let request_model_lists = |pane: &ConversationPane, effects: &mut Vec<Effect>| {
                let lists = pane.model_picker.wanted_lists(pane.model_catalog.as_ref());
                if !lists.is_empty() {
                    effects.push(Effect::ModelLists(lists));
                }
            };
            let mut controls = |ui: &mut Ui,
                                pane: &mut ConversationPane,
                                io: &ConversationIo<'_>,
                                effects: &mut Vec<Effect>| {
                // The settings of a compact lane open in a menu of their own.
                if locked {
                    ui.visuals_mut().disabled_alpha = 1.0;
                }
                if let Some(choice) = selectors(
                    ui,
                    pane,
                    (role, can_switch_role),
                    picker,
                    |ui, slot| match slot {
                        Slot::Before => {
                            if !web {
                                shield_pressed |= super::review::shield(ui, &shield, !locked);
                            }
                        }
                        Slot::After => {
                            if let Some(model) = reminders {
                                crate::core_client::reminders::trigger(
                                    ui, model, project, thread, effects,
                                );
                            }
                        }
                    },
                ) {
                    if exists {
                        if io.syncing {
                            pane.notice(thread, crate::core_client::NOT_SENT_SYNCING.into());
                        } else {
                            pane.model_saving = true;
                            effects.push(Effect::ModelChoice(thread.clone(), choice));
                        }
                    } else {
                        pane.draft_model_choices
                            .insert(thread.to_string(), choice.clone());
                        pane.model_choice = choice;
                    }
                }
                if shield_pressed {
                    pane.review_dialog = Some(thread.clone());
                }
                if compact_space.is_none() {
                    super::review::dialog(ui, pane, io, project, thread, exists, effects);
                    request_model_lists(pane, effects);
                }
                if !lane {
                    attachments(ui, io, project, thread, locked, effects);
                }
                if compact_space.is_none() {
                    super::queue::reattach_hint(ui, io, thread);
                }
            };
            let mut stacked = false;
            let mut send_fits = true;
            let wanted = if let Some(space) = compact_space.filter(|space| space.lane) {
                let fit = budget::height(
                    space.height - frame_margin - fixed,
                    wanted,
                    min_input,
                    space.preferred_question_room,
                    space.find_room,
                );
                stacked = fit.stacked;
                send_fits = fit.send_fits;
                lane_summary = fit.summary;
                request_model_lists(pane, effects);
                if !stacked && send_fits && web_dom::available(ui.ctx()) {
                    // The inline fallback already reserves at least a control-height row.
                    // Use that height for the editor too, rather than centering a shorter
                    // one-line box next to the 40pt actions.
                    fit.input.max(WEB_CONTROL)
                } else {
                    fit.input
                }
            } else if let Some(space) = compact_space {
                let room = space.height - frame_margin;
                let min_row = min_input.max(WEB_CONTROL);
                // Give questions only what is left after the *wrapped* notices
                // and the minimum editor/action row, not a fixed estimate.
                question_room = space
                    .preferred_question_room
                    .min((room - fixed - min_row).max(0.0));
                let room = room - question_room;
                // Reserve a touch-height row first. Settings and attachments can scroll
                // instead of displacing it. Long drafts scroll inside the textarea when
                // the keyboard leaves less room than their measured height.
                let controls_room = ((room - fixed - min_row - SP_1) * 0.5).max(0.0);
                let used = if controls_room > 0.0 {
                    let scroll = egui::ScrollArea::vertical()
                        .id_salt("composer-controls")
                        .min_scrolled_height(0.0)
                        .max_height(controls_room)
                        .auto_shrink([false, true])
                        .show(ui, |ui| controls(ui, pane, io, effects));
                    scroll.inner_rect.height().min(scroll.content_size.y) + SP_1
                } else {
                    0.0
                };
                // Keep an open picker's reads alive even if no settings row fits.
                request_model_lists(pane, effects);
                wanted.min((room - fixed - used).max(min_input))
            } else {
                controls(ui, pane, io, effects);
                wanted
            };
            let slot = stacked.then(|| compact_lane::editor_slot(ui, wanted));
            let (height, align) = if lane {
                (
                    if stacked {
                        WEB_CONTROL
                    } else {
                        wanted.max(WEB_CONTROL)
                    },
                    egui::Align::Center,
                )
            } else if wanted < min_input + 0.5 * ui.text_style_height(&egui::TextStyle::Body) {
                // One line: the input and the button beside it share their middle.
                (wanted.max(primary_action::side(ui)), egui::Align::Center)
            } else {
                (wanted, egui::Align::BOTTOM)
            };
            let row = egui::vec2(ui.available_width(), height);
            let layout = egui::Layout::left_to_right(align);
            let side_reclaim = if lane && !stacked {
                budget::inline_side_reclaim(row.x)
            } else {
                0.0
            };
            let mut show_actions_and_input = |ui: &mut Ui| {
                if !web {
                    attach_button(
                        ui,
                        pane,
                        (io.sending, io.sync_shown, io.syncing),
                        locked,
                        project,
                        thread,
                        effects,
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(align), |ui| {
                    let draft_text = lock_text.as_deref().unwrap_or_else(|| {
                        io.drafts
                            .get(thread.as_str())
                            .map_or("", |d| d.text.as_str())
                    });
                    let has_attachments = io
                        .attachment_drafts
                        .get(thread.as_str())
                        .is_some_and(|files| !files.is_empty());
                    let queues = activity.root_active
                        && !completing
                        && !matches!(parse_input(draft_text), ComposerInput::Command { .. });
                    // A locked composer keeps the button it sent with, and never turns into Stop.
                    let has_content = locked || !draft_text.trim().is_empty() || has_attachments;
                    // The header's Continue moved here: the same condition, the same command.
                    // Not for a thread that is only accepted: nothing of its root is known.
                    let continuable = !activity.root_active && presence == Presence::Listed;
                    let primary = Primary::choose(
                        stop.filter(|_| can_stop),
                        has_content,
                        queues,
                        continuable,
                    );
                    let label = primary.label();
                    // What a press of the button acts on, named in the frame it is drawn: a press
                    // that began on the button of another run or thread is not a click of this one.
                    let target = match primary {
                        p if p.stops() => stop.map_or_else(String::new, stop_target),
                        Primary::Continue => format!("continue:{thread}:{:?}", pane.composer_role),
                        _ => format!("send:{thread}"),
                    };
                    primary_action::lock_on_change(ui, thread, has_content, primary, locked);
                    let dom = web_dom::available(ui.ctx());
                    let round = primary_action::side(ui);
                    let settings_menu = input_id.with(("lane-settings", thread));
                    let settings_open = lane && egui::Popup::is_id_open(ui.ctx(), settings_menu);
                    let inline = (lane && !stacked).then(|| {
                        let paste = if dom { round } else { 0.0 };
                        budget::inline(
                            ui.available_width(),
                            round,
                            paste,
                            ui.spacing().item_spacing.x,
                            settings_open && side_reclaim == 0.0,
                        )
                    });
                    let preview = slot.or_else(|| {
                        inline.map(|layout| {
                            let row = ui.available_rect_before_wrap();
                            egui::Rect::from_min_size(
                                egui::pos2(row.left(), row.center().y - wanted * 0.5),
                                egui::vec2(layout.input, wanted),
                            )
                        })
                    });
                    let can_send = send_fits
                        && preview.is_none_or(|rect| readable_lane_input(ui, rect, min_input))
                        && !locked
                        && !pane.model_saving
                        && io.can_send(thread.as_str())
                        && (!draft_text.trim().is_empty() || has_attachments);
                    // Enter and a click still reach the send and are refused with a word to the
                    // person; the button only looks off once the replacement is shown.
                    let send_enabled = can_send && !io.sync_shown;
                    // The one button at the right end: Stop, Stop agents, Queue or Send. It is off
                    // for a moment after a send, as the Queue that was just pressed turns into
                    // Stop once the draft is empty.
                    let clicks = click_ops::shown(ui.ctx());
                    let pending = match primary {
                        p if p.stops() => stop
                            .filter(|stop| clicks.stopping(stop))
                            .map(|_| Kind::Stop),
                        Primary::Continue => clicks.pending(&Target::Continue(thread.clone())),
                        _ => None,
                    };
                    let primary_enabled = !locked
                        && pending.is_none()
                        && !primary_action::locked(ui, thread)
                        && if primary.stops() || primary == Primary::Continue {
                            !io.sync_shown
                        } else {
                            send_enabled
                        };
                    let mut send = false;
                    let primary_pressed = if dom {
                        // The page's own buttons: a press on them does not take the keyboard
                        // from the text input, which a button of the canvas would.
                        let enabled = primary_enabled && ui.is_enabled();
                        web_dom::button(
                            ui,
                            web_dom::Button {
                                key: SEND_KEY,
                                label,
                                enabled,
                                busy: locked,
                                held: false,
                                primary: !primary.stops(),
                                paste_into: None,
                                icon: Some(primary.web_icon()),
                                danger: primary.stops(),
                                badge: primary.badge(),
                                target: Some(&target),
                            },
                            web_dom::round_button_size(),
                        )
                    } else {
                        primary_action::show(
                            ui,
                            primary,
                            (primary_enabled, pending.map(Kind::progress)),
                            locked,
                            round,
                            &target,
                        )
                        .clicked()
                    };
                    if primary_pressed && (primary.stops() || primary == Primary::Continue) {
                        // This frame is drawn again, so that it shows the button as waiting.
                        ui.ctx().request_discard("show the button as waiting");
                    }
                    if primary_pressed && primary == Primary::Continue {
                        effects.push(Effect::send(continue_action(
                            project,
                            thread,
                            pane.composer_role,
                        )));
                        primary_action::lock(ui, thread);
                    } else if primary_pressed {
                        match stop.filter(|_| primary.stops()) {
                            Some(stop) => {
                                // A pass that is laid out again must not replay the press.
                                let key = egui::Id::unique(("composer-primary-stop", thread));
                                let frame = ui.ctx().cumulative_frame_nr();
                                let fresh = ui.data_mut(|data| {
                                    let fresh = data.get_temp::<u64>(key) != Some(frame);
                                    data.insert_temp(key, frame);
                                    fresh
                                });
                                if fresh {
                                    effects.push(Effect::send(stop_action(stop)));
                                    // Only the Stop of an automatic restart is locked: the
                                    // Stop of a running root does not lock the button, as it
                                    // never did, so a draft typed next is queued at once.
                                    if primary == Primary::StopAutoRestart {
                                        primary_action::lock(ui, thread);
                                    }
                                }
                            }
                            None => send = true,
                        }
                    }
                    if dom && inline.is_none_or(|layout| layout.paste) {
                        let enabled = !locked && ui.is_enabled();
                        web_dom::button(
                            ui,
                            web_dom::Button {
                                key: PASTE_KEY,
                                label: "Paste",
                                enabled,
                                busy: false,
                                held: locked,
                                primary: false,
                                paste_into: Some(INPUT_KEY),
                                icon: Some(web_dom::Icon::Paste),
                                danger: false,
                                badge: None,
                                target: None,
                            },
                            web_dom::round_button_size(),
                        );
                    }
                    let expand = lane
                        && inline.is_none_or(|layout| layout.expand)
                        && ui
                            .add_enabled_ui(!locked, |ui| {
                                compact_lane::control(
                                    ui,
                                    icons::CORNERS_OUT,
                                    "Edit message full screen",
                                )
                            })
                            .inner
                            .clicked();
                    if lane && inline.is_none_or(|layout| layout.settings) {
                        let settings = compact_lane::control(ui, icons::GEAR, "Message settings");
                        // The settings row owns the model picker's modal. Closing its
                        // popup on a click inside that modal would also hide the picker.
                        let close = if ui.memory(|memory| memory.top_modal_layer().is_some()) {
                            egui::PopupCloseBehavior::IgnoreClicks
                        } else {
                            egui::PopupCloseBehavior::CloseOnClickOutside
                        };
                        egui::Popup::menu(&settings)
                            .id(settings_menu)
                            .close_behavior(close)
                            .show(|ui| {
                                ui.spacing_mut().interact_size = egui::Vec2::splat(TOUCH_TARGET);
                                controls(ui, pane, io, effects);
                            });
                    } else if settings_open {
                        egui::Popup::close_id(ui.ctx(), settings_menu);
                        pane.model_picker.close();
                        ui.ctx().request_discard("lane settings no longer fits");
                        ui.ctx().request_repaint();
                    }
                    let mut lane_field;
                    let ui = if let Some(slot) = slot {
                        lane_field = ui.new_child(
                            egui::UiBuilder::new()
                                .id_salt("lane-editor")
                                .max_rect(slot)
                                .layout(egui::Layout::top_down(egui::Align::LEFT)),
                        );
                        &mut lane_field
                    } else {
                        ui
                    };
                    // A thin bar takes 6 pt of the text's width once the content is taller
                    // than the viewport. On the pass where a typed character first makes
                    // it so, that narrows the width the rows were wrapped at and one more
                    // wraps, so the input would grow for a frame. The bar floats over the
                    // input's own margin instead, so the width does not depend on it.
                    ui.spacing_mut().scroll.floating_allocated_width = 0.0;
                    let draft = io.drafts.entry(thread.to_string()).or_default();
                    let mut dom_edit = None;
                    let mut shown = lock_text.clone();
                    let input = if dom {
                        let enabled = ui.is_enabled();
                        // The page's text input over the space the field takes; the page
                        // reports how tall the text is, and the pass is redone when it grows.
                        let focus = std::mem::take(&mut pane.completion.focus_requested);
                        let size = egui::vec2(ui.available_width(), wanted);
                        let mut field =
                            web_dom::Field::new(INPUT_KEY, web_dom::Kind::Multiline, "Message")
                                .hint(WEB_HINT)
                                .focus(focus)
                                .read_only(locked || !enabled)
                                .faded(!enabled)
                                .measure_content();
                        let text = shown.as_mut().unwrap_or(&mut draft.text);
                        field.look.pad_y = web_dom::COMPOSER_FIELD_PAD_Y;
                        let edit = if lane {
                            // A scrolling opaque textarea can cover unrelated WebGL
                            // pixels above its bounds. Paint its fill on the canvas;
                            // text, border, focus and scrolling still belong to the DOM.
                            let (rect, response) =
                                ui.allocate_exact_size(size, egui::Sense::hover());
                            ui.painter()
                                .rect_filled(rect, field.look.radius, field.look.fill);
                            field.look.fill = egui::Color32::TRANSPARENT;
                            field.show_in(ui, text, rect, response)
                        } else {
                            field.show(ui, text, size)
                        };
                        let response = edit.response.clone();
                        dom_edit = Some(edit);
                        response
                    } else {
                        // A scroll area takes the top of the room it is given: placed in a
                        // box of its own height, the row's alignment puts that box (the middle
                        // of one line, the bottom of several).
                        ui.allocate_ui_with_layout(
                            egui::vec2(ui.available_width(), wanted),
                            egui::Layout::top_down(egui::Align::LEFT),
                            |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt("composer-scroll")
                                    .min_scrolled_width(0.0)
                                    .min_scrolled_height(wanted)
                                    .max_height(wanted)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.with_layout(
                                            egui::Layout::top_down(egui::Align::LEFT),
                                            |ui| {
                                                if let Some(cursor) =
                                                    pane.completion.pending_cursor.take()
                                                {
                                                    let mut state =
                                                        egui::text_edit::TextEditState::load(
                                                            ui.ctx(),
                                                            input_id,
                                                        )
                                                        .unwrap_or_default();
                                                    state.cursor.set_char_range(Some(
                                                        egui::text::CCursorRange::one(
                                                            egui::text::CCursor::new(cursor),
                                                        ),
                                                    ));
                                                    state.store(ui.ctx(), input_id);
                                                }
                                                // A buffer that cannot be edited keeps the
                                                // focus and the look, and takes no input.
                                                let mut sent = shown.as_deref().unwrap_or("");
                                                let text: &mut dyn egui::TextBuffer = if locked {
                                                    &mut sent
                                                } else {
                                                    &mut draft.text
                                                };
                                                ui.add(
                                    egui::TextEdit::multiline(text)
                                        .id(input_id)
                                        .hint_text(
                                            "Message, /command or @file  (Shift+Enter: newline)",
                                        )
                                        // Tab is captured for the completions before
                                        // egui sees it; a leaked one must not move focus.
                                        .lock_focus(true)
                                        .desired_rows(1)
                                        .desired_width(f32::INFINITY)
                                        .min_size(egui::vec2(0.0, min_input))
                                        .return_key(egui::KeyboardShortcut::new(
                                            egui::Modifiers::SHIFT,
                                            egui::Key::Enter,
                                        ))
                                        .frame(egui::Frame::NONE.inner_margin(egui::vec2(
                                            COMPOSER_INPUT_PAD.0,
                                            COMPOSER_INPUT_PAD.1,
                                        )))
                                        .background_color(palette().INPUT),
                                )
                                            },
                                        )
                                        .inner
                                    })
                                    .inner
                            },
                        )
                        .inner
                    };
                    measured = dom_edit
                        .as_ref()
                        .map_or_else(|| input.rect.height(), |edit| edit.content_height)
                        .clamp(min_input, COMPOSER_MAX_HEIGHT);
                    if dom_edit.is_none() {
                        input.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Message")
                        });
                    }
                    let dom_changed = dom_edit.as_ref().is_some_and(|edit| edit.changed);
                    // A read-only buffer still reports input as a change: none of it is one.
                    if !locked && dom_changed {
                        web_edit(thread, draft);
                    } else if !locked && input.changed() {
                        draft.revision += 1;
                        // Words that were all deleted take the hint to attach again
                        // with them; a restored image-only input starts empty without
                        // any change of the input, so its hint stays.
                        if draft.text.is_empty() {
                            draft.reattach = Default::default();
                        }
                    }
                    let input_focused =
                        input.has_focus() || dom_edit.as_ref().is_some_and(|edit| edit.focused);
                    // Words still being converted by an input method are not a message: neither the
                    // key nor the button sends them.
                    let converting = dom_edit.as_ref().is_some_and(|edit| edit.composing);
                    let send = send && !converting;
                    let enter = match &dom_edit {
                        Some(edit) => edit.submitted && !converting,
                        None => {
                            input.has_focus()
                                && !ime
                                && ui.input(|i| {
                                    i.key_pressed(egui::Key::Enter)
                                        && !i.modifiers.shift
                                        && !i.modifiers.command
                                })
                        }
                    };
                    let will_send = (send || enter)
                        && can_send
                        && (!lane || readable_lane_input(ui, input.rect, min_input));
                    // No sheet opens over a message that goes out in this pass.
                    if expand
                        && !will_send
                        && !converting
                        && let Some(key) = full_editor.as_deref()
                    {
                        crate::core_client::web_shell::ask_fullscreen_edit(
                            ui.ctx(),
                            key,
                            "Edit message",
                            &draft.text,
                        );
                    }
                    if !dom && std::mem::take(&mut pane.completion.focus_requested) {
                        input.request_focus();
                    }
                    pane.completion.focused = input_focused;
                    pane.completion.cursor =
                        egui::text_edit::TextEditState::load(ui.ctx(), input_id)
                            .and_then(|state| state.cursor.char_range())
                            .map(|range| range.primary.index.0);
                    ui.data_mut(|d| d.insert_temp(ime_id, ime && pane.completion.focused));
                    if was_focused && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        if !items.is_empty() {
                            pane.completion.dismiss(&draft.text);
                        } else if let Some(stop) = stop
                            .filter(|_| can_stop)
                            // The Stop of an automatic restart is pressed with the button, never by Escape.
                            .filter(|stop| {
                                !matches!(stop.expected, ObservedStop::AutomaticWakeFailure { .. })
                            })
                            && !click_ops::shown(ui.ctx()).stopping(stop)
                        {
                            effects.push(Effect::send(stop_action(stop)));
                            ui.ctx().request_discard("show the button as waiting");
                        }
                        input.request_focus();
                    } else if will_send {
                        if submit(pane, io, project, thread, role, effects) {
                            primary_action::lock(ui, thread);
                            draw_held(ui, pane);
                        }
                        input.request_focus();
                    }
                });
            };
            if side_reclaim > 0.0 {
                // Reclaim the frame's side padding for this row only. Moving the
                // notices would change their wrapping and the stack threshold.
                let (_, row) = ui.allocate_space(row);
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("narrow-inline-composer")
                        .max_rect(row.expand2(egui::vec2(side_reclaim, 0.0)))
                        .layout(layout),
                );
                show_actions_and_input(&mut child);
            } else {
                ui.allocate_ui_with_layout(row, layout, show_actions_and_input);
            }
        });
    });
    if (measured - stored).abs() > 0.5 {
        ui.data_mut(|data| data.insert_temp(measured_id, measured));
        ui.ctx().request_discard("composer input rows changed");
        ui.ctx().request_repaint();
    }
    if release_waiting_send(
        pane,
        io,
        project,
        thread,
        activity.role(pane.composer_role),
        effects,
    ) {
        primary_action::lock(ui, thread);
        draw_held(ui, pane);
    }
    // The panel below the transcript is sized from the last pass, so a list of
    // completions or files that appears or goes is laid out again at once instead of
    // spilling under the panels beneath it for a frame.
    let height_id = input_id.with("frame-height");
    let height = frame.response.rect.height();
    let last = ui.data(|data| data.get_temp::<f32>(height_id));
    if last.is_none_or(|last| (last - height).abs() > 0.5) {
        ui.data_mut(|data| data.insert_temp(height_id, height));
        if last.is_some() {
            ui.ctx().request_discard("composer height changed");
            ui.ctx().request_repaint();
        }
    }
    compact_space.map(|space| {
        let summary_and_find = if lane_summary {
            budget::summary_room(space.find_room)
        } else if lane {
            space.find_room
        } else {
            0.0
        };
        let left = space.height - height - summary_and_find;
        let lane_question_row = lane && space.preferred_question_room > 0.0 && left >= TOUCH_TARGET;
        if lane_question_row {
            question_room = TOUCH_TARGET;
        }
        CompactRoom {
            status: left - question_room,
            lane_summary,
            lane_question_row,
        }
    })
}

/// The completion keys and list of the draft; an accepted candidate is applied to
/// the draft at once. Returns the candidates shown.
fn completions(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    io: &mut ConversationIo<'_>,
    thread: &ThreadId,
    ime: bool,
    focused: bool,
) -> Vec<CompletionItem> {
    // The Web offers no completion list: tapping an entry would take the focus, and with it the
    // keyboard, from the text input of the page. A command typed out in full is still taken.
    if crate::core_client::web_shell::is_web(ui.ctx()) {
        return Vec::new();
    }
    let text = io
        .drafts
        .get(thread.as_str())
        .map_or("", |draft| draft.text.as_str());
    let mention = mention_query(text, pane.completion.cursor).is_some();
    // The skills offered are read again each time a mention starts, so a skill
    // added meanwhile completes without a watcher.
    pane.skills.refresh_wanted |= pane.mentions.refresh(ui.ctx(), mention);
    let items = pane.completion.items(text, OFFERED, &pane.mentions.index);
    let state = &mut pane.completion;
    state.selected = state.selected.min(items.len().saturating_sub(1));
    let tabs = std::mem::take(&mut state.tab_presses);
    let keyed = completion_keys(ui, &items, text, &mut state.selected, tabs, ime, focused);
    let picked = completion_list(ui, &items, state.selected).or(keyed);
    if let Some(item) = picked {
        let draft = io.drafts.entry(thread.to_string()).or_default();
        if state.accept(&mut draft.text, &item) {
            draft.revision += 1;
        }
    }
    items
}

/// Where an extra control of the selector row sits around the role and model.
enum Slot {
    Before,
    After,
}

/// The escalation shield, the role, the model and the reminders in one wrapping row, in
/// that order; returns the model chosen in this frame. `extra` draws the shield for
/// [`Slot::Before`] and the reminders for [`Slot::After`].
fn selectors(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    (role, can_switch_role): (ComposerRole, bool),
    picker: PickerAvailability,
    mut extra: impl FnMut(&mut Ui, Slot),
) -> Option<ModelChoice> {
    let mut row = |ui: &mut Ui| {
        ui.horizontal_wrapped(|ui| {
            extra(ui, Slot::Before);
            let (icon, label) = match role {
                ComposerRole::Worker => (icons::ROBOT, "Worker"),
                ComposerRole::Orchestrator => (icons::TREE_STRUCTURE, "Orchestrator"),
            };
            let response = ui
                .add_enabled(
                    can_switch_role,
                    egui::Button::new(icons::with_icon(icon, label)),
                )
                .on_hover_text("Switch the role that receives your message")
                .on_disabled_hover_text("Locked for this thread");
            let accessible = format!("Role: {label}");
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, can_switch_role, &accessible)
            });
            if response.clicked() {
                pane.composer_role = match role {
                    ComposerRole::Worker => ComposerRole::Orchestrator,
                    ComposerRole::Orchestrator => ComposerRole::Worker,
                };
            }
            let chosen = pane.model_picker.show(
                ui,
                pane.model_catalog.as_ref(),
                &pane.model_details,
                &pane.model_choice,
                role == ComposerRole::Orchestrator,
                picker,
            );
            extra(ui, Slot::After);
            chosen
        })
        .inner
    };
    // The pointer's row is small ghosts; a finger keeps the sizes of the Web's controls.
    if crate::core_client::web_shell::is_web(ui.ctx()) {
        row(ui)
    } else {
        compact_controls(ui, (6.0, FONT_SMALL), |ui| {
            ghost_hover(ui);
            row(ui)
        })
    }
}

/// The "+" left of the input opens the file picker; it waits while the thread's
/// message is being sent, as pasted and dropped files do.
fn attach_button(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    (sending, sync_shown, syncing): (&std::collections::BTreeSet<String>, bool, bool),
    locked: bool,
    project: &ProjectId,
    thread: &ThreadId,
    effects: &mut Vec<Effect>,
) {
    let enabled = !locked && !sending.contains(thread.as_str()) && !sync_shown;
    let picked = ui
        .add_enabled_ui(enabled, |ui| {
            attach_plus_button(ui)
                .on_disabled_hover_text(if sync_shown {
                    crate::core_client::SYNCING
                } else {
                    crate::core_client::WAIT_FOR_SEND_TO_ATTACH
                })
                .clicked()
        })
        .inner;
    if picked {
        pane.intakes
            .push((project.clone(), thread.clone(), Intake::ChooseFiles));
        pane.submit_intakes(ui.ctx(), (sending, syncing), effects);
    }
}

/// The files being read and a chip per file with Remove, in one wrapping row; Retry
/// upload offers again what the core did not take.
fn attachments(
    ui: &mut Ui,
    io: &ConversationIo<'_>,
    project: &ProjectId,
    thread: &ThreadId,
    locked: bool,
    effects: &mut Vec<Effect>,
) {
    let sending = locked || io.sending.contains(thread.as_str());
    let loading = io
        .loading_attachments
        .get(thread.as_str())
        .copied()
        .unwrap_or(0);
    let files = io
        .attachment_drafts
        .get(thread.as_str())
        .map(Vec::as_slice)
        .unwrap_or_default();
    if loading == 0 && files.is_empty() {
        return;
    }
    let rows: Vec<_> = files
        .iter()
        .map(|file| AttachmentRowView {
            key: &file.id,
            filename: &file.file.filename,
            media_type: &file.file.media_type,
            bytes: file.file.bytes.len(),
            status: if file.reference.is_some() {
                AttachmentRowStatus::Ready
            } else if file.uploading {
                AttachmentRowStatus::Uploading
            } else if file.uncertain {
                AttachmentRowStatus::Failed("Upload state unknown")
            } else {
                AttachmentRowStatus::Failed("Upload failed")
            },
            removable: !sending && !file.uploading,
        })
        .collect();
    let pending = files
        .iter()
        .any(|file| file.reference.is_none() && !file.uploading && !file.uncertain);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(SP_1, SP_1);
        preparing(ui, loading);
        if let Some(index) = attachment_chips(ui, &rows) {
            effects.push(Effect::RemoveAttachment {
                thread: thread.clone(),
                id: files[index].id.clone(),
            });
        }
        if pending && retry_upload_button(ui).clicked() {
            effects.push(Effect::RetryAttachments {
                project: project.clone(),
                thread: thread.clone(),
            });
        }
    });
}

/// Starts a side question: its card is registered first, so that the read of its answer
/// follows the command. A refusal leaves `draft`, when there is one, as it was.
fn start_btw(
    pane: &mut ConversationPane,
    thread: &ThreadId,
    question: String,
    draft: Option<(String, u64)>,
    effects: &mut Vec<Effect>,
) {
    let operation_id = OperationId::new(uuid::Uuid::new_v4().to_string()).unwrap();
    effects.push(Effect::AskBtw {
        thread: thread.clone(),
        operation: operation_id.clone(),
        question: question.clone(),
    });
    effects.push(Effect::send(Action::Command {
        command: Command::Execution(ExecutionCommand::AskBtw(AskBtw {
            operation_id,
            thread: thread.clone(),
            question,
        })),
        draft,
    }));
    pane.notices.remove(thread.as_str());
}

/// "Explain this" pressed on `selection`, a part of an assistant reply: a side question
/// asking for what it rests on, with no draft in it, so that what is typed in the composer
/// and the files attached to it stay as they are. A selection the core would refuse is not
/// cut to fit; the person is asked to select again.
pub(in crate::core_client) fn explain(
    pane: &mut ConversationPane,
    thread: &ThreadId,
    selection: &str,
    effects: &mut Vec<Effect>,
) {
    if pane.btw_asking {
        pane.notice(thread, BTW_BUSY.into());
        return;
    }
    let question = crate::core_client::transcript::explain::request(selection);
    let ask = AskBtw {
        operation_id: OperationId::new(uuid::Uuid::new_v4().to_string()).unwrap(),
        thread: thread.clone(),
        question,
    };
    if let Err(error) = ask.validate() {
        pane.notice(
            thread,
            format!("That selection cannot be explained ({error}). Select a shorter or plainer part and try again."),
        );
        return;
    }
    start_btw(pane, thread, ask.question, None, effects);
}

/// A message sent before the project's sandbox review default was known: it goes out once the
/// default is known, exactly as it was when the person sent it. A changed draft, a Yolo default
/// that was not shown yet, or leaving the screen cancels it; a send that is not allowed right
/// now (files still arriving, a model choice being saved) stays queued.
fn release_waiting_send(
    pane: &mut ConversationPane,
    io: &mut ConversationIo<'_>,
    project: &ProjectId,
    thread: &ThreadId,
    role: ComposerRole,
    effects: &mut Vec<Effect>,
) -> bool {
    let Some(waiting) = pane.review_send_waiting.as_ref() else {
        return false;
    };
    if waiting.thread != *thread || io.presence(thread.as_str()) != Presence::New {
        pane.review_send_waiting = None;
        return false;
    }
    let draft = io.drafts.get(thread.as_str());
    let attached: Vec<_> = io
        .attachment_drafts
        .get(thread.as_str())
        .into_iter()
        .flatten()
        .filter_map(|i| i.reference.as_ref().map(|reference| reference.id.clone()))
        .collect();
    if draft.is_none_or(|draft| draft.revision != waiting.revision)
        || attached != waiting.attachments
        || role != waiting.role
    {
        pane.review_send_waiting = None;
        pane.notice(thread, super::review::DRAFT_CHANGED_WHILE_WAITING.into());
        return false;
    }
    if !super::review::default_known(pane, thread, waiting.inherits) {
        return false;
    }
    if super::review::unseen_yolo(pane, thread, waiting.inherits) {
        pane.review_send_waiting = None;
        pane.notice(thread, super::review::YOLO_DEFAULT_APPEARED.into());
        return false;
    }
    if pane.model_saving || !io.can_send(thread.as_str()) {
        return false;
    }
    pane.review_send_waiting = None;
    submit(pane, io, project, thread, role, effects)
}

/// A send that was held is queued and drawn by another pass, asked for at once: within this
/// frame when one more pass is allowed, else as the next frame.
fn draw_held(ui: &egui::Ui, pane: &ConversationPane) {
    if pane.held.is_some() {
        ui.ctx()
            .request_discard("a message is held for the next pass");
        ui.ctx().request_repaint();
    }
}

/// Carries out a slash command, or sends the draft as a message.
fn submit(
    pane: &mut ConversationPane,
    io: &mut ConversationIo<'_>,
    project: &ProjectId,
    thread: &ThreadId,
    role: ComposerRole,
    effects: &mut Vec<Effect>,
) -> bool {
    if pane.model_saving {
        return false;
    }
    let exists = io.presence(thread.as_str()) != Presence::New;
    let attachments: Vec<_> = io
        .attachment_drafts
        .get(thread.as_str())
        .into_iter()
        .flatten()
        .filter_map(|i| i.reference.as_ref().map(|reference| reference.id.clone()))
        .collect();
    let Some(draft) = io.drafts.get_mut(thread.as_str()) else {
        return false;
    };
    let ctx = Ctx {
        project,
        thread,
        exists,
    };
    let clear = crate::core_client::Draft::clear;
    match slash::dispatch(&draft.text, &ctx) {
        Outcome::Chat => {}
        // As a message, the text stays until the core accepts it, so a refused
        // command keeps it; the files wait for the next message (see `takes_files`).
        Outcome::Command(mut command) => {
            if let Command::Conversation(ConversationCommand::CreateGoal(goal)) = &mut *command {
                let Some(review) = super::review::creation(pane, thread) else {
                    super::review::wait_for_default(
                        pane,
                        io.syncing,
                        thread,
                        draft.revision,
                        attachments,
                        role,
                        false,
                    );
                    return false;
                };
                goal.thread_review = Some(review);
            }
            effects.push(Effect::send(Action::Command {
                command: *command,
                draft: Some((thread.to_string(), draft.revision)),
            }));
            pane.notices.remove(thread.as_str());
            return true;
        }
        Outcome::Help(text) => {
            clear(draft);
            pane.notice(thread, text);
            return false;
        }
        Outcome::Usage(text) => {
            pane.notice(thread, text);
            return false;
        }
        Outcome::NewConversation => {
            clear(draft);
            pane.navigation = Some(Navigation::NewConversation(project.clone()));
            return false;
        }
        Outcome::Btw(_) if pane.btw_asking => {
            pane.notice(thread, BTW_BUSY.into());
            return false;
        }
        // The draft goes when the core accepts, and a refusal keeps it; the card is
        // registered first so that its read follows the command.
        Outcome::Btw(question) => {
            let draft = Some((thread.to_string(), draft.revision));
            start_btw(pane, thread, question, draft, effects);
            return false;
        }
        // A Worker in a thread of its own: the screen stays on this one, and the files
        // wait for the next message.
        Outcome::Run(text) => {
            // The new thread takes the project's default, not this screen's choice: the default
            // shown here is what it is created against, and none known means none started.
            let Some(review) = super::review::inherited(pane) else {
                super::review::wait_for_default(
                    pane,
                    io.syncing,
                    thread,
                    draft.revision,
                    attachments,
                    role,
                    true,
                );
                return false;
            };
            let chat = SendChat {
                project: project.clone(),
                thread: ThreadId::new(uuid::Uuid::new_v4().to_string()).unwrap(),
                submission_id: SubmissionId::new(uuid::Uuid::new_v4().to_string()).unwrap(),
                composer_role: ComposerRole::Worker,
                text,
                skills: Vec::new(),
                attachments: Vec::new(),
                model_preference: None,
                fork_seed: None,
                thread_review: Some(review),
            };
            effects.push(Effect::send(Action::Command {
                command: Command::Conversation(ConversationCommand::CreateExecution(chat)),
                draft: Some((thread.to_string(), draft.revision)),
            }));
            pane.notices.remove(thread.as_str());
            pane.notice(thread, RUN_STARTED.into());
            return true;
        }
    }
    let mut unlisted = false;
    let known = pane.skills.project.as_ref() == Some(project);
    let state = pane.skills.state.as_ref().filter(|_| known);
    let fetching = known && pane.skills.fetching;
    let skills = match skills::resolve(&draft.text, state, fetching) {
        SkillSend::Send(names) => names,
        SkillSend::Unlisted => {
            unlisted = true;
            Vec::new()
        }
        SkillSend::Wait => {
            effects.push(Effect::RefreshSkills(project.clone()));
            pane.notice(thread, WAITING_FOR_SKILLS.into());
            return false;
        }
        SkillSend::TooMany => {
            pane.notice(thread, TOO_MANY_SKILLS.into());
            return false;
        }
    };
    let thread_review = if exists {
        None
    } else {
        let Some(review) = super::review::creation(pane, thread) else {
            super::review::wait_for_default(
                pane,
                io.syncing,
                thread,
                draft.revision,
                attachments,
                role,
                false,
            );
            return false;
        };
        Some(review)
    };
    let submission = uuid::Uuid::new_v4().to_string();
    let chat = SendChat {
        project: project.clone(),
        thread: thread.clone(),
        submission_id: SubmissionId::new(submission.clone()).unwrap(),
        composer_role: role,
        text: draft.text.clone(),
        skills,
        attachments,
        model_preference: if exists {
            None
        } else {
            match &pane.model_choice {
                ModelChoice::RoleDefault => None,
                ModelChoice::Explicit(p) => Some(p.clone()),
            }
        },
        fork_seed: None,
        thread_review,
    };
    let command = if exists {
        Command::Conversation(ConversationCommand::SendChat(chat))
    } else {
        Command::Conversation(ConversationCommand::CreateExecution(chat))
    };
    let action = Action::Command {
        command,
        draft: Some((thread.to_string(), draft.revision)),
    };
    // The desktop holds the message for one pass: it is drawn as sending now and queued in the
    // next one.
    if io.web_outbox.desktop() {
        if pane.held.is_some() {
            return false;
        }
        pane.held = Some(HeldSend::take(
            draft,
            thread.clone(),
            submission,
            action,
            (io.projection, io.epoch, io.syncing),
            super::ready_files(io.attachment_drafts, thread.as_str()),
        ));
    } else {
        effects.push(Effect::send(action));
    }
    pane.notices.remove(thread.as_str());
    if unlisted {
        pane.notice(thread, SKILLS_UNLISTED.into());
    }
    true
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use egui::{Event, Key, Modifiers, RawInput};

    use super::*;

    #[derive(Debug)]
    struct Dropped(PathBuf);

    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &Path {
            &self.0
        }

        fn bytes(&self) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }

    fn tab(shift: bool) -> Event {
        Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: if shift {
                Modifiers::SHIFT
            } else {
                Modifiers::NONE
            },
        }
    }

    fn ids() -> (ProjectId, ThreadId) {
        (ProjectId::new("p").unwrap(), ThreadId::new("t").unwrap())
    }

    fn capture(pane: &mut ConversationPane, events: Vec<Event>) -> RawInput {
        let (project, thread) = ids();
        let mut raw = RawInput {
            events,
            ..RawInput::default()
        };
        pane.capture_input(&mut raw, Some(&project), Some(&thread));
        raw
    }

    fn intakes(pane: &ConversationPane) -> Vec<String> {
        pane.intakes
            .iter()
            .map(|(_, thread, intake)| match intake {
                Intake::Clipboard => format!("{thread}: clipboard"),
                Intake::Files(paths) => format!("{thread}: {paths:?}"),
                Intake::ChooseFiles => format!("{thread}: choose"),
            })
            .collect()
    }

    // Given: the composer focused
    // When: Tab, Shift+Tab, a typed tab and a key repeat arrive
    // Then: the presses are kept for the completions and none reaches egui
    #[test]
    fn a_focused_composer_takes_tab_for_its_completions() {
        let mut pane = ConversationPane::default();
        pane.completion.focused = true;
        let mut repeat = tab(false);
        if let Event::Key { repeat: r, .. } = &mut repeat {
            *r = true;
        }
        let a = Event::Text("a".into());
        let raw = capture(
            &mut pane,
            vec![
                tab(false),
                tab(true),
                Event::Text("\t".into()),
                repeat,
                a.clone(),
            ],
        );
        assert_eq!(raw.events, [a]);
        assert_eq!(pane.completion.tab_presses, [false, true]);
    }

    // Given: the composer not focused
    // Then: Tab and dropped files are left alone, and an empty paste still goes
    #[test]
    fn an_unfocused_composer_leaves_the_input_alone() {
        let mut pane = ConversationPane::default();
        let (project, thread) = ids();
        let mut raw = RawInput {
            events: vec![tab(false), Event::Paste(String::new())],
            dropped_files: vec![Arc::new(Dropped("/tmp/a.png".into()))],
            ..RawInput::default()
        };
        pane.capture_input(&mut raw, Some(&project), Some(&thread));
        assert_eq!(raw.events, [tab(false)]);
        assert_eq!(raw.dropped_files.len(), 1);
        assert!(pane.completion.tab_presses.is_empty() && pane.intakes.is_empty());
    }

    // Given: the composer focused on a selected thread
    // When: an empty paste alone, an empty paste beside text, and dropped files arrive
    // Then: the lone empty paste reads the clipboard, the text paste stays text, and
    //       the dropped files are attached
    #[test]
    fn an_image_paste_and_dropped_files_become_attachments() {
        let mut pane = ConversationPane::default();
        pane.completion.focused = true;
        let raw = capture(&mut pane, vec![Event::Paste(String::new())]);
        assert!(raw.events.is_empty());
        assert_eq!(intakes(&pane), ["t: clipboard"]);

        pane.intakes.clear();
        let text = Event::Paste("hello".into());
        let raw = capture(&mut pane, vec![Event::Paste(String::new()), text.clone()]);
        assert_eq!(raw.events, [text]);
        assert!(pane.intakes.is_empty());

        let (project, thread) = ids();
        let mut raw = RawInput {
            dropped_files: vec![Arc::new(Dropped("/tmp/a.png".into()))],
            ..RawInput::default()
        };
        pane.capture_input(&mut raw, Some(&project), Some(&thread));
        assert!(raw.dropped_files.is_empty());
        assert_eq!(intakes(&pane), [r#"t: ["/tmp/a.png"]"#]);
    }

    // Given: a selection the core would refuse (too long, or with a control character)
    // When: it is explained
    // Then: nothing is sent or cut to fit, and the person is asked to select again
    #[test]
    fn a_selection_the_core_would_refuse_is_not_cut_but_asked_again() {
        let (_, thread) = ids();
        for selection in [
            "あ".repeat(workbench_protocol::limits::MAX_TEXT_BYTES / 3 + 1),
            "bell\u{7}".to_owned(),
        ] {
            let mut pane = ConversationPane::default();
            let mut effects = Vec::new();
            explain(&mut pane, &thread, &selection, &mut effects);
            assert!(effects.is_empty(), "sent {} effects", effects.len());
            let notices = &pane.notices[thread.as_str()];
            assert_eq!(notices.len(), 1);
            assert!(
                notices[0].contains("Select a shorter or plainer part"),
                "{}",
                notices[0]
            );
        }
    }

    // Given: a side question still being answered
    // When: a selection is explained
    // Then: nothing is sent and the person is told why
    #[test]
    fn a_selection_is_not_explained_while_a_side_question_is_being_answered() {
        let (_, thread) = ids();
        let mut pane = ConversationPane {
            btw_asking: true,
            ..ConversationPane::default()
        };
        let mut effects = Vec::new();
        explain(&mut pane, &thread, "a part", &mut effects);
        assert!(effects.is_empty());
        assert_eq!(pane.notices[thread.as_str()], [BTW_BUSY]);
    }
}
