//! The card that shows one question group and takes its answers: the same card in the
//! conversation (above the composer) and in the Questions tab.

use egui::{Key, RichText, Ui};
use workbench_protocol::commands::{AnswerUserQuestionGroup, Command, QuestionGroupAnswer};
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::namespaces::QuestionsCommand;
use workbench_protocol::views::{QuestionContextPlacement, QuestionContextReport};

use super::{Drawn, GroupState, MAX_ANSWER_BYTES, QuestionGroup, QuestionsState, valid_answer};
use crate::core_client::cache::{Cache, QuestionContext};
use crate::core_client::click_ops::{self, Kind};
use crate::core_client::connection::Action;
use crate::core_client::ref_chips::{CardCandidate, report_refs};
use crate::core_client::shell::Effect;
use crate::panes::transcript_widgets::request_card;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::{ghost, hidden_text, pending_button};

/// What a card needs to know besides the group.
pub(in crate::core_client) struct CardView<'a> {
    pub cache: &'a Cache,
    pub connected: bool,
    /// The conversation's card has a Details button that opens Decisions on this group;
    /// Decisions' own card has none.
    pub details: bool,
    /// Where the card is drawn (`conversation`, `decisions`): the page's element for its
    /// answer is named by it, since the same group may be drawn in two places at once. Unlike the
    /// place of the card in the layout, it is the same in one column and in the dock.
    pub place: &'static str,
    /// The conversation the window has selected, for what the reports' references offer.
    pub selected: Option<(&'a ProjectId, &'a ThreadId)>,
    /// What Decisions adds between the question and its answer: what the asker attached, what
    /// woke it and its plan.
    pub extras: Option<&'a Extras<'a>>,
}

pub(in crate::core_client) type Extras<'a> = dyn Fn(&mut Ui, &mut Vec<Effect>) + 'a;

/// How tall a card may be.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::core_client) enum Fit {
    /// As tall as what it holds: a list of cards scrolls around it.
    Content,
    /// At most `max` points, frame included. The frame, the card's title and the line under it
    /// stay in place and only what follows scrolls inside the frame, so a scrolled card never
    /// loses its borders. With `fill` the card is exactly `max` tall (a height the person chose).
    Within { max: f32, fill: bool },
}

/// The least height the scrolled part of a [`Fit::Within`] card is given.
fn body_min(ui: &Ui) -> f32 {
    ui.spacing().interact_size.y * 2.0
}

/// An estimate of the frame, the card's title and the line under it: what a [`Fit::Within`]
/// card shows whatever it scrolls (the line is taken as one row; a wrapped one scrolls less).
fn chrome(ui: &Ui) -> f32 {
    let spacing = ui.spacing();
    2.0 * (SP_2 + STATUS_STROKE)
        + ui.text_style_height(&egui::TextStyle::Body)
        + SP_2
        + spacing.interact_size.y
        + 2.0 * spacing.item_spacing.y
}

/// Whether a card of `max` points can keep its frame and title still and scroll the rest
/// ([`Fit::Within`]); below this it is drawn whole inside a scroll area of its own.
pub(in crate::core_client) fn fits(ui: &Ui, max: f32) -> bool {
    max >= chrome(ui) + body_min(ui)
}

/// The color of a question's text and of the lead's note: between the muted lines around
/// them and the title, so that they read clearly without competing with it.
fn body_color() -> egui::Color32 {
    let p = palette();
    let mix = |muted: u8, text: u8| {
        let (muted, text) = (f32::from(muted), f32::from(text));
        // Rounded to the nearest; the values stay within 0..=255.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let mixed = (muted + (text - muted) * 0.6).round() as u8;
        mixed
    };
    egui::Color32::from_rgb(
        mix(p.TEXT_MUTED.r(), p.TEXT.r()),
        mix(p.TEXT_MUTED.g(), p.TEXT.g()),
        mix(p.TEXT_MUTED.b(), p.TEXT.b()),
    )
}

/// Below this width the card's buttons take their short names.
const NARROW: f32 = 360.0;

/// Draws the card of an open group. Sends nothing by itself: the Send button pushes one
/// effect carrying every answer, and only when every question has a valid one. Returns the
/// height of the card's frame.
pub(in crate::core_client) fn group_card(
    ui: &mut Ui,
    state: &mut QuestionsState,
    group: &QuestionGroup<'_>,
    view: &CardView<'_>,
    fit: Fit,
    effects: &mut Vec<Effect>,
) -> f32 {
    let mut frame = 0.0;
    let top = ui.cursor().top();
    let gid = group.id.as_str().to_owned();
    let size = group.members.len();
    let active = state.active.get(&gid).copied().unwrap_or(0).min(size - 1);
    // A sent group is the same card, read-only: the note, the reports around it, the heading
    // tabs and each question with the answer that was sent.
    let sent = group.state() == GroupState::Answered;
    ui.push_id(("question-group", gid.as_str()), |ui| {
        request_card(
            ui,
            if sent {
                "Answered question"
            } else {
                "Question for you"
            },
            R_LG,
            |ui| {
                let origin = origin_line(view.cache, group, state);
                let details = view.details.then(|| {
                    if ui.available_width() < NARROW {
                        "Details"
                    } else {
                        "Question details"
                    }
                });
                // A card of fixed height cuts the line of where it comes from to one row when
                // its wrapped rows would leave the question less than its least room; a cut
                // label shows the whole line on hover, and Details opens the group in Decisions.
                let wrap = match fit {
                    Fit::Content => true,
                    Fit::Within { max, .. } => {
                        let above = ui.cursor().top() - ui.max_rect().top();
                        let room = max
                            - 2.0 * (SP_2 + STATUS_STROKE)
                            - above
                            - 2.0 * ui.spacing().item_spacing.y
                            - body_min(ui);
                        origin_height(ui, &origin, details) <= room
                    }
                };
                let mode = if wrap {
                    egui::TextWrapMode::Wrap
                } else {
                    egui::TextWrapMode::Truncate
                };
                if let Some(details) = details {
                    egui::Sides::new().shrink_left().wrap_mode(mode).show(
                        ui,
                        |ui| ui.label(muted(origin.as_str())),
                        |ui| {
                            if ui.add(ghost(details)).clicked() {
                                effects.push(Effect::OpenDecision(
                                    crate::core_client::decisions::Target::Group(group.id.clone()),
                                ));
                            }
                        },
                    );
                } else {
                    ui.add(egui::Label::new(muted(origin.as_str())).wrap_mode(mode));
                }
                let Fit::Within { max, fill } = fit else {
                    card_body(ui, state, group, view, active, effects);
                    frame = ui.min_rect().height() + 2.0 * (SP_2 + STATUS_STROKE);
                    return;
                };
                // What is left of `max` under the lines above, inside the frame's margins and
                // stroke at the top and bottom. The scroll area is the group's, so the next
                // group starts at its own title.
                let used = ui.cursor().top() - ui.max_rect().top() + 2.0 * (SP_2 + STATUS_STROKE);
                let height = (max - used).max(body_min(ui));
                egui::ScrollArea::vertical()
                    .id_salt(("question-card-body", gid.as_str()))
                    .max_height(height)
                    .min_scrolled_height(if fill { height } else { 0.0 })
                    .auto_shrink([false, !fill])
                    .show(ui, |ui| card_body(ui, state, group, view, active, effects));
                frame = ui.min_rect().height() + 2.0 * (SP_2 + STATUS_STROKE);
            },
        );
    });
    let drawn = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), top..=ui.cursor().top());
    let shown = if view.place == "decisions" {
        Drawn::OpenRow
    } else {
        Drawn::Card
    };
    state.want_context(ui, drawn, view.cache, group, shown, view.connected, effects);
    frame
}

/// What follows the card's title and origin: the group's title, the lead's note, the reports
/// around it, the questions and their answers.
fn card_body(
    ui: &mut Ui,
    state: &mut QuestionsState,
    group: &QuestionGroup<'_>,
    view: &CardView<'_>,
    active: usize,
    effects: &mut Vec<Effect>,
) {
    let gid = group.id.as_str();
    let size = group.members.len();
    let current = group.members[active];
    // Every group's context is read (the core knows which have reports). A thread known not to
    // be a lane has none, so its card says neither that they are awaited nor that the read
    // failed, and keeps its layout.
    let plain = view
        .cache
        .threads
        .get(group.thread().as_str())
        .is_some_and(|thread| !thread.lane);
    let context = view
        .cache
        .question_contexts
        .get(gid)
        .filter(|context| !(plain && matches!(context, QuestionContext::Failed { .. })));
    let awaited = !plain && state.context_requested(group.id);
    let sent = group.state() == GroupState::Answered;
    ui.add(egui::Label::new(RichText::new(group.title()).strong()).wrap());
    if let Some(note) = &group.members[0].lead_note {
        section(
            ui,
            gid,
            "note",
            "Note from the lead".to_owned(),
            true,
            |ui| {
                ui.add(egui::Label::new(RichText::new(note).color(body_color())).wrap());
            },
        );
    }
    context_lines(ui, gid, view, context, awaited, false, effects);
    heading_tabs(ui, state, group, active);
    // The reports above can appear or disappear while this label is selected. Its egui
    // selection must not be transferred to the next label when that changes the widget order.
    let body_id = ui.make_persistent_id(("question-body", &current.id));
    ui.scope_builder(egui::UiBuilder::new().scope_id(body_id), |ui| {
        ui.add(egui::Label::new(RichText::new(&current.body).color(body_color())).wrap());
    });
    ui.add(
        egui::Label::new(
            RichText::new(if current.blocking {
                "Work that depends on this answer is waiting"
            } else {
                "Optional answer"
            })
            .small()
            .color(palette().TEXT_MUTED),
        )
        .wrap(),
    );
    if let Some(extras) = view.extras {
        extras(ui, effects);
    }
    if sent {
        sent_answer(ui, current);
    } else {
        answer_input(ui, state, group, view.place, active, size);
        over_limit_note(ui, state.draft(gid, current.id.as_str()));
        send_row(ui, state, group, view, active, effects);
        state.old_drafts(ui, view.cache, group, active, effects);
    }
    context_lines(ui, gid, view, context, awaited, true, effects);
}

/// A part of the card that can be folded under its `title`. Whether it is open is kept per
/// group and part in egui's memory for as long as the window is open, never saved: the same
/// group drawn in the conversation and in the Questions tab is open in both or in neither,
/// while each place keeps a header of its own.
fn section(
    ui: &mut Ui,
    gid: &str,
    part: &str,
    title: String,
    open: bool,
    body: impl FnOnce(&mut Ui),
) {
    let shared = egui::Id::unique(("question-section-open", gid, part));
    let open = ui
        .data(|data| data.get_temp::<bool>(shared))
        .unwrap_or(open);
    let header = egui::CollapsingHeader::new(muted(title))
        .id_salt(("question-section", gid, part))
        .open(Some(open))
        .wrap_mode(egui::TextWrapMode::Truncate)
        .show(ui, body)
        .header_response;
    if header.clicked() {
        ui.data_mut(|data| data.insert_temp(shared, !open));
    }
}

/// The height of the line of where a group comes from, wrapped beside the details button.
fn origin_height(ui: &Ui, origin: &str, details: Option<&str>) -> f32 {
    let spacing = ui.spacing();
    let button = details.map_or(0.0, |details| {
        egui::WidgetText::from(details)
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Button,
            )
            .size()
            .x
            + 2.0 * spacing.button_padding.x
            + spacing.item_spacing.x
    });
    let text = egui::WidgetText::from(muted(origin)).into_galley(
        ui,
        Some(egui::TextWrapMode::Wrap),
        (ui.available_width() - button).max(0.0),
        egui::TextStyle::Body,
    );
    let least = if details.is_some() {
        spacing.interact_size.y
    } else {
        0.0
    };
    text.size().y.max(least)
}

fn origin_line(cache: &Cache, group: &QuestionGroup<'_>, state: &QuestionsState) -> String {
    let mut parts = Vec::new();
    if let Some(thread) = cache
        .threads
        .get(group.thread().as_str())
        .filter(|thread| thread.lane)
    {
        parts.push(format!("Lane: {}", thread.title));
    }
    if group.members[0].routed_by_lead {
        parts.push("via lead".to_owned());
    }
    parts.push(if group.blocking() {
        "Blocking".to_owned()
    } else {
        "Optional".to_owned()
    });
    let size = group.members.len();
    parts.push(if group.state() == GroupState::Answered {
        format!("{size}/{size} sent")
    } else {
        format!("{}/{size} typed", state.filled(group))
    });
    parts.join(" · ")
}

fn heading_tabs(ui: &mut Ui, state: &mut QuestionsState, group: &QuestionGroup<'_>, active: usize) {
    let gid = group.id.as_str();
    ui.horizontal_wrapped(|ui| {
        for (slot, question) in group.members.iter().enumerate() {
            let filled = if group.state() == GroupState::Answered {
                question.answer.is_some()
            } else {
                valid_answer(state.draft(gid, question.id.as_str()))
            };
            let label = format!(
                "{}/{} {}{}",
                slot + 1,
                group.members.len(),
                question.heading,
                if filled { " ✓" } else { "" }
            );
            // A heading longer than the card's width is cut short; the whole stays in the
            // tooltip.
            if ui
                .add(egui::Button::selectable(slot == active, label).truncate())
                .on_hover_text(&question.heading)
                .clicked()
            {
                state.active.insert(gid.to_owned(), slot);
            }
        }
    });
}

/// The answer that was sent for a question, and the options it was chosen from.
fn sent_answer(ui: &mut Ui, question: &workbench_protocol::views::QuestionView) {
    for option in &question.options {
        let chosen = question
            .answer
            .as_ref()
            .is_some_and(|answer| answer.text == *option);
        ui.add_enabled(false, egui::Button::selectable(chosen, option).wrap());
    }
    if let Some(answer) = &question.answer {
        ui.add(egui::Label::new(muted(format!("Answer sent: {}", answer.text))).wrap());
    }
}

fn answer_input(
    ui: &mut Ui,
    state: &mut QuestionsState,
    group: &QuestionGroup<'_>,
    place: &str,
    active: usize,
    size: usize,
) {
    let gid = group.id.as_str();
    let question = group.members[active];
    let qid = question.id.as_str();
    let key = (gid.to_owned(), qid.to_owned());
    for (at, option) in question.options.iter().enumerate() {
        // Lit only for a draft that was set by pressing this option, not one that was typed
        // to read the same.
        let chosen = state.picked.get(&key) == Some(&at) && state.draft(gid, qid) == option;
        if ui
            .add(egui::Button::selectable(chosen, option).wrap())
            .clicked()
        {
            *state.draft_mut(gid, qid) = option.clone();
            state.picked.insert(key.clone(), at);
        }
    }
    // Scoped to this card's place: the conversation and the Questions tab may both draw the
    // group at once.
    let input_id = ui.scope_id().with(("answer-input", qid));
    if state.focus.as_ref() == Some(&(gid.to_owned(), active)) {
        state.focus = None;
        ui.memory_mut(|memory| memory.request_focus(input_id));
    }
    let advance = enter_moves_on(ui, state, input_id, active, size);
    if crate::core_client::web_shell::is_web(ui.ctx()) {
        let before = state.draft(gid, qid).to_owned();
        let draft = state.draft_mut(gid, qid);
        // The draft is the group's; the page's element and the sheet belong to the place the card is
        // drawn in, as the conversation and Decisions may show the same question at once.
        crate::core_client::web_shell::edit_through_sheet(
            ui,
            &format!("answer:{place}:{gid}:{qid}"),
            "Answer",
            "Type an answer (free text or pick an option)",
            draft,
        );
        if *draft != before {
            state.picked.remove(&key);
        }
        return;
    }
    // The person may pull the input's bottom-right corner down for a longer answer; the height
    // is kept with the draft, never saved.
    let grown = state.answer_heights.get(&key).copied().unwrap_or(0.0);
    let draft = state.draft_mut(gid, qid);
    let response = ui.add(
        egui::TextEdit::multiline(draft)
            .id(input_id)
            .hint_text("Type an answer (free text or pick an option)")
            .desired_width(f32::INFINITY)
            .desired_rows(2)
            .min_size(egui::vec2(0.0, grown)),
    );
    if response.changed() {
        state.picked.remove(&key);
    }
    if let Some(height) = answer_grip(ui, input_id.with("grow"), response.rect) {
        state.answer_heights.insert(key, height);
    }
    if advance {
        state.active.insert(gid.to_owned(), active + 1);
        state.focus = Some((gid.to_owned(), active + 1));
        ui.ctx().request_repaint();
    }
}

/// Says so, in the error colour and with the numbers, when the typed answer is longer than the
/// core accepts: otherwise Send just stays refused with no sign of why.
fn over_limit_note(ui: &mut Ui, draft: &str) {
    let over = draft.len().saturating_sub(MAX_ANSWER_BYTES);
    if over == 0 {
        return;
    }
    ui.add(
        egui::Label::new(
            RichText::new(format!(
                "Answer is too long: {} of {MAX_ANSWER_BYTES} bytes allowed ({over} over). Shorten it to send.",
                draft.len()
            ))
            .color(palette().ERROR_FG),
        )
        .wrap(),
    );
}

/// The tallest an answer input is pulled to.
const ANSWER_MAX_HEIGHT: f32 = 480.0;

/// The corner at the bottom right of the answer input that pulls it taller (never below its
/// two rows), drawn over the input like egui's own resize corner. Returns the height asked for
/// while it is dragged.
fn answer_grip(ui: &mut Ui, id: egui::Id, input: egui::Rect) -> Option<f32> {
    let size = egui::Vec2::splat(ui.visuals().resize_corner_size);
    let corner = egui::Rect::from_min_size(input.max - size, size);
    let grip = ui.interact(corner, id, egui::Sense::drag());
    grip.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Splitter, true, "Answer height"));
    let active = grip.hovered() || grip.dragged();
    if active {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
    }
    let stroke = egui::Stroke::new(
        1.0,
        if active {
            palette().TEXT
        } else {
            palette().TEXT_MUTED
        },
    );
    let end = corner.max - egui::vec2(2.0, 2.0);
    let mut step = 3.0;
    while step < size.x {
        ui.painter().line_segment(
            [
                egui::pos2(end.x - step, end.y),
                egui::pos2(end.x, end.y - step),
            ],
            stroke,
        );
        step += 4.0;
    }
    (grip.dragged() && grip.drag_delta().y != 0.0).then(|| {
        ui.ctx().request_repaint();
        (input.height() + grip.drag_delta().y).clamp(0.0, ANSWER_MAX_HEIGHT)
    })
}

/// Enter in the input of a question that has one after it goes to the next question;
/// Shift+Enter, Enter in the last question or in a group of one, and the Enter that
/// confirms a Japanese IME conversion all stay in the text (a line break or the
/// confirmation) and never send. Returns whether to move on.
fn enter_moves_on(
    ui: &mut Ui,
    state: &mut QuestionsState,
    input_id: egui::Id,
    active: usize,
    size: usize,
) -> bool {
    let composing_before = state.composing;
    let mut ime_this_frame = false;
    ui.input(|input| {
        for event in &input.events {
            if let egui::Event::Ime(ime) = event {
                ime_this_frame = true;
                state.composing =
                    matches!(ime, egui::ImeEvent::Preedit { text, .. } if !text.is_empty());
            }
        }
    });
    let focused = ui.memory(|memory| memory.has_focus(input_id));
    if !focused || active + 1 >= size || composing_before || ime_this_frame {
        return false;
    }
    if ui.input(|input| input.modifiers.shift) {
        return false;
    }
    ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Enter))
}

/// The first question without a valid answer, looking from the one after `active` to the end
/// and then from the start. `None` when the open question itself has no answer (it is what is
/// missing) or when every question has one (the answers can be sent).
fn next_unanswered(
    state: &QuestionsState,
    group: &QuestionGroup<'_>,
    active: usize,
) -> Option<usize> {
    let gid = group.id.as_str();
    let answered = |slot: usize| valid_answer(state.draft(gid, group.members[slot].id.as_str()));
    let size = group.members.len();
    if !answered(active) {
        return None;
    }
    (1..size)
        .map(|step| (active + step) % size)
        .find(|slot| !answered(*slot))
}

fn send_row(
    ui: &mut Ui,
    state: &mut QuestionsState,
    group: &QuestionGroup<'_>,
    view: &CardView<'_>,
    active: usize,
    effects: &mut Vec<Effect>,
) {
    let size = group.members.len();
    let filled = state.filled(group);
    let target = click_ops::Target::Answer(group.id.clone());
    let clicks = click_ops::shown(ui.ctx());
    let waiting = clicks.pending(&target).is_some();
    // A send the core refused, or one not confirmed, can be made again.
    if !waiting && clicks.note(&target).is_some() {
        state.sent.remove(group.id.as_str());
    }
    let sent = waiting || state.sent.contains_key(group.id.as_str());
    // The open question is answered but others are not: the way on is the next unanswered
    // question, not a Send that is refused.
    if !sent && let Some(next) = next_unanswered(state, group, active) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Next question").clicked() {
                let gid = group.id.as_str();
                state.active.insert(gid.to_owned(), next);
                state.focus = Some((gid.to_owned(), next));
                ui.ctx().request_repaint();
            }
            ui.label(muted(format!("{filled}/{size} answers ready")));
        });
        return;
    }
    let open = group.state() == GroupState::Open;
    let reason = if !view.connected {
        Some("The core is not connected".to_owned())
    } else if crate::core_client::changes_off(ui.ctx()) {
        Some(crate::core_client::SYNCING.to_owned())
    } else if !open {
        Some("Waiting for the rest of the questions to arrive".to_owned())
    } else if sent {
        Some("The answers were sent; waiting for the core".to_owned())
    } else if filled < size {
        Some(format!(
            "Answer every question first (up to {MAX_ANSWER_BYTES} bytes each)"
        ))
    } else {
        None
    };
    let label = if size == 1 {
        "Send answer"
    } else {
        "Send answers"
    };
    ui.horizontal_wrapped(|ui| {
        let button = if waiting {
            let button = egui::Button::new(hidden_text(label));
            pending_button(ui, button, Kind::Answer.progress())
        } else {
            ui.add_enabled(reason.is_none(), egui::Button::new(label))
                .on_disabled_hover_text(reason.as_deref().unwrap_or_default())
        };
        ui.label(muted(format!("{filled}/{size} answers ready")));
        if button.clicked() && reason.is_none() {
            ui.ctx().request_discard("show the button as waiting");
            let projection = state.projection;
            // Refused by the send while the cut is replaced: not recorded as sent, so the
            // answers can go again.
            if !crate::core_client::reads_held(ui.ctx()) {
                state.sent.insert(group.id.to_string(), projection);
            }
            let gid = group.id.as_str();
            effects.push(Effect::send(Action::Command {
                command: Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(
                    AnswerUserQuestionGroup {
                        thread: group.thread().clone(),
                        group_id: group.id.clone(),
                        answers: group
                            .members
                            .iter()
                            .map(|question| QuestionGroupAnswer {
                                question_id: question.id.clone(),
                                question_revision: question.routing_revision,
                                answer: state.draft(gid, question.id.as_str()).to_owned(),
                            })
                            .collect(),
                    },
                )),
                draft: None,
            }));
        }
    });
    click_ops::lines_in_view(ui, &target);
}

/// The lane's reports around the group: those from before it was asked above the question,
/// those from after below it, each folded under a heading that counts them, each with its
/// references. Nothing is drawn for a group without reports; a read that failed says so and
/// leaves the question answerable.
fn context_lines(
    ui: &mut Ui,
    gid: &str,
    view: &CardView<'_>,
    context: Option<&QuestionContext>,
    requested: bool,
    after: bool,
    effects: &mut Vec<Effect>,
) {
    match context {
        Some(QuestionContext::Loaded { context: found, .. }) => {
            // Said once, on the side above the question, even when no report could be shown.
            if !after && found.unreadable_reports > 0 {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "{} of the lane's reports could not be read",
                            found.unreadable_reports
                        ))
                        .small()
                        .color(palette().WARNING_FG),
                    )
                    .wrap(),
                );
            }
            let wanted = if after {
                QuestionContextPlacement::After
            } else {
                QuestionContextPlacement::Before
            };
            let mut reports: Vec<&QuestionContextReport> = found
                .reports
                .iter()
                .filter(|report| report.placement == wanted)
                .collect();
            reports.sort_by_key(|report| report.seq);
            if reports.is_empty() {
                return;
            }
            let (part, title) = if after {
                ("after", "Reported after the questions")
            } else {
                ("before", "Reported before the questions")
            };
            let title = format!("{title} ({})", reports.len());
            let mut chips = Vec::new();
            section(ui, gid, part, title, false, |ui| {
                for report in reports {
                    let referenced = if report.explicit {
                        " (names a question)"
                    } else {
                        ""
                    };
                    ui.add(
                        egui::Label::new(muted(format!(
                            "#{}{referenced}: {}",
                            report.seq.0, report.summary
                        )))
                        .wrap(),
                    );
                    if !report.refs.is_empty() || report.unreadable_refs > 0 {
                        ui.push_id((report.lane_thread.as_str(), report.seq.0), |ui| {
                            report_refs(
                                ui,
                                view.cache,
                                &report.refs,
                                report.unreadable_refs,
                                view.selected,
                                None,
                                &mut chips,
                            );
                        });
                    }
                }
            });
            effects.extend(chips.into_iter().map(CardCandidate::effect));
        }
        Some(QuestionContext::Failed { reason, .. }) if !after => {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Could not read the lane's reports: {reason}"))
                        .small()
                        .color(palette().WARNING_FG),
                )
                .wrap(),
            );
        }
        None if requested && !after => {
            ui.label(muted("Reading the lane's reports…"));
        }
        _ => {}
    }
}

/// The warning that unanswered questions of an earlier version can no longer be shown, for the
/// conversation they were asked in (`Some`) or for every conversation (`None`). They cannot be
/// answered: the agent has to ask again.
pub(in crate::core_client) fn legacy_notice(
    ui: &mut Ui,
    cache: &Cache,
    thread: Option<&workbench_protocol::ids::ThreadId>,
) {
    use crate::core_client::cache::LegacyQuestions;
    let Some(LegacyQuestions::Loaded(found)) = &cache.legacy_questions else {
        return;
    };
    let mut lines = Vec::new();
    for entry in found {
        if thread.is_some_and(|wanted| entry.thread.as_ref() != Some(wanted)) {
            continue;
        }
        let name = entry
            .thread
            .as_ref()
            .and_then(|id| cache.threads.get(id.as_str()))
            .map_or_else(
                || "A conversation".to_owned(),
                |thread| thread.title.clone(),
            );
        let kind = if entry.lane { "lane" } else { "conversation" };
        lines.push(format!(
            "{name} ({kind}): {} unanswered question(s) from before the update can no longer be shown or answered. Ask the agent to ask again.",
            entry.count
        ));
    }
    for line in lines {
        ui.add(egui::Label::new(RichText::new(line).small().color(palette().WARNING_FG)).wrap());
    }
}

/// The share of the conversation's height the questions above the composer may take; a
/// longer question scrolls inside it, so the composer is never pushed out of the window.
pub(in crate::core_client) const DOCK_MAX: f32 = 0.4;

/// The share of the conversation's height the questions keep when the band of the queue, goal
/// and plan wants the room too: the band gives up what is above it before the questions do.
pub(in crate::core_client) const DOCK_MIN: f32 = 0.3;

/// The height of the questions above the composer.
pub(in crate::core_client) struct DockRoom {
    /// What they take unless the person chose a height.
    pub height: f32,
    /// The most the person can pull them to: what the composer, the band and the notice left.
    pub limit: f32,
}

pub(in crate::core_client) fn lane_disclosure(
    ui: &mut Ui,
    groups: &[QuestionGroup<'_>],
    open: &mut bool,
) {
    use crate::core_client::conversation::compact_lane::{disclosure, warning_chip};
    let (count, blocking) = groups
        .iter()
        .flat_map(|group| group.members.iter())
        .filter(|question| question.is_pending())
        .fold((0, false), |(count, blocking), question| {
            (count + 1, blocking || question.blocking)
        });
    let title = if count == 1 {
        "1 question".to_owned()
    } else {
        format!("{count} questions")
    };
    let label = if *open {
        "Hide questions"
    } else {
        "Open questions"
    };
    if disclosure(ui, label, *open, |ui| {
        ui.label(title);
        if blocking {
            warning_chip(ui, "Blocking", "A question blocks progress");
        }
    }) {
        *open = !*open;
    }
}

/// How many waiting groups the list above the composer shows before it scrolls.
const LIST_ROWS: usize = 3;

/// One group's card above the band of the queue, goal and plan and the composer: the oldest
/// open group, or the one picked from the list of those waiting. Answering it brings up the
/// next. The card keeps its frame and header still while its question scrolls inside it; only
/// a window too short for that scrolls the whole card.
pub(in crate::core_client) fn dock(
    ui: &mut Ui,
    state: &mut QuestionsState,
    view: &CardView<'_>,
    groups: &[QuestionGroup<'_>],
    room: &DockRoom,
    effects: &mut Vec<Effect>,
) {
    let Some(oldest) = groups.first() else {
        return;
    };
    let compact = crate::core_client::web_shell::compact(ui.ctx());
    let rest = groups.len() - 1;
    // With nothing else waiting there is no list to show or to close.
    if rest == 0 {
        state.expanded = false;
    }
    if !state.expanded {
        state.dock_selected = None;
    }
    let shown = state
        .dock_selected
        .as_deref()
        .and_then(|id| groups.iter().find(|group| group.id.as_str() == id))
        .unwrap_or(oldest);
    // A height the person chose holds while the group it was chosen for is the one shown; a
    // touch screen has none.
    if state
        .dock_height
        .as_ref()
        .is_some_and(|(group, _)| group != shown.id.as_str())
    {
        state.dock_height = None;
    }
    let chosen = (!compact)
        .then(|| state.dock_height.as_ref().map(|(_, height)| *height))
        .flatten();
    // What goes under the card: the button that opens and closes the list of the waiting
    // groups, and that list when it is open. The card's frame and its question's least room
    // come first; the list takes as many rows as are left, up to `LIST_ROWS`. With no row
    // left the button offers the groups in a menu instead of opening an empty list.
    let spacing = ui.spacing();
    let row = spacing.interact_size.y + spacing.item_spacing.y;
    let more = if rest > 0 { row } else { 0.0 };
    let base = SP_2 + spacing.item_spacing.y + more;
    let spare = room.height - base - chrome(ui) - body_min(ui);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let fitting = (spare / row).floor().max(0.0) as usize;
    let rows = fitting.min(groups.len()).min(LIST_ROWS);
    let menu = rows == 0;
    #[allow(clippy::cast_precision_loss)]
    let list = if state.expanded && !menu {
        rows as f32 * row
    } else {
        0.0
    };
    let under = base + list;
    // The card's frame: the room's share, or the height the person chose, and never more than
    // what leaves the list and the button above the composer.
    let most = room.limit - under;
    let card_max = chosen.unwrap_or(room.height - under).min(most);
    // The panel around this is as tall as the last frame's card, which the card would
    // otherwise take as its limit and never grow past.
    if !compact {
        ui.set_max_height(card_max + under);
    }
    if fits(ui, card_max) {
        let top = ui.cursor().top();
        let fit = Fit::Within {
            max: card_max,
            fill: chosen.is_some(),
        };
        let card = group_card(ui, state, shown, view, fit, effects);
        if !compact {
            resize_edge(ui, state, shown, top, card, most);
        }
        waiting_list(ui, state, groups, shown, list);
        show_more(ui, state, groups, shown, menu);
        return;
    }
    // Too little room to keep the card's frame still: the card scrolls whole. The area is the
    // shown group's: its scroll offset must not carry over to the next group once this one is
    // answered, which starts at its own title.
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(("question-dock", shown.thread().as_str(), shown.id.as_str()))
        .max_height(if compact {
            room.height
        } else {
            card_max + SP_2
        })
        .auto_shrink([false, true]);
    if compact {
        // The default minimum scroll viewport (64 points) can exceed the panel when
        // the keyboard is up. A larger virtual viewport makes the last rows unreachable.
        scroll = scroll.min_scrolled_height(0.0);
    }
    scroll.show(ui, |ui| {
        group_card(ui, state, shown, view, Fit::Content, effects);
        if compact {
            waiting_list(ui, state, groups, shown, list);
            show_more(ui, state, groups, shown, menu);
        }
    });
    if !compact {
        waiting_list(ui, state, groups, shown, list);
        show_more(ui, state, groups, shown, menu);
    }
}

/// The groups waiting above the composer, oldest first, while their list is open: the one
/// pressed is shown in the card. `height` is what the dock left for it; nothing is drawn
/// without it.
fn waiting_list(
    ui: &mut Ui,
    state: &mut QuestionsState,
    groups: &[QuestionGroup<'_>],
    shown: &QuestionGroup<'_>,
    height: f32,
) {
    if !state.expanded || height <= 0.0 {
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt(("question-dock-list", shown.thread().as_str()))
        .max_height(height)
        .min_scrolled_height(0.0)
        .auto_shrink([false, true])
        .show(ui, |ui| group_rows(ui, state, groups, shown));
}

/// One row for each waiting group; pressing one shows it in the card.
fn group_rows(
    ui: &mut Ui,
    state: &mut QuestionsState,
    groups: &[QuestionGroup<'_>],
    shown: &QuestionGroup<'_>,
) {
    for group in groups {
        let title = group.title();
        if ui
            .add(egui::Button::selectable(group.id == shown.id, title).truncate())
            .on_hover_text(title)
            .clicked()
        {
            state.expanded = true;
            state.dock_selected = Some(group.id.to_string());
        }
    }
}

/// The card's top edge, which the person drags to make the card above the composer taller or
/// shorter: between what keeps its frame still and `most`. `card` is its height now.
fn resize_edge(
    ui: &mut Ui,
    state: &mut QuestionsState,
    group: &QuestionGroup<'_>,
    top: f32,
    card: f32,
    most: f32,
) {
    let x = ui.max_rect().x_range();
    let edge = egui::Rect::from_x_y_ranges(x, top..=top + SP_1 + STATUS_STROKE);
    let id = ui
        .scope_id()
        .with(("question-dock-edge", group.id.as_str()));
    let handle = ui.interact(edge, id, egui::Sense::drag());
    handle.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Splitter, true, "Question card height")
    });
    if handle.hovered() || handle.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        ui.painter().hline(
            x,
            top + STATUS_STROKE,
            egui::Stroke::new(2.0 * STATUS_STROKE, palette().TEXT),
        );
    }
    if handle.dragged() && handle.drag_delta().y != 0.0 {
        let least = chrome(ui) + body_min(ui);
        let height = (card - handle.drag_delta().y).clamp(least, most.max(least));
        state.dock_height = Some((group.id.to_string(), height));
        ui.ctx().request_repaint();
    }
}

/// The button that opens the list of the groups waiting besides the one in the card, and
/// closes it again, back to the oldest. With `menu` (no row of the list fits) it opens a menu
/// of the groups instead, which also offers the way back to the oldest once another is shown.
fn show_more(
    ui: &mut Ui,
    state: &mut QuestionsState,
    groups: &[QuestionGroup<'_>],
    shown: &QuestionGroup<'_>,
    menu: bool,
) {
    let rest = groups.len().saturating_sub(1);
    if rest == 0 {
        return;
    }
    if menu {
        let button = ui.add(ghost(format!("{rest} more question(s) waiting")));
        egui::Popup::menu(&button).show(|ui| {
            group_rows(ui, state, groups, shown);
            if state.expanded && ui.button("Show the oldest question only").clicked() {
                state.expanded = false;
            }
        });
        return;
    }
    let label = if state.expanded {
        "Show the oldest question only".to_owned()
    } else {
        format!("{rest} more question(s) waiting")
    };
    if ui.add(ghost(label)).clicked() {
        state.expanded = !state.expanded;
    }
}

#[cfg(test)]
mod tests {
    use super::body_color;
    use crate::theme::tokens::{Palette, install_palette};

    // Given: the Graphite and Tokyo Night palettes
    // When: the color of a question's text is taken
    // Then: it is the one agreed on: 60% of the way from the muted color to the text color
    #[test]
    fn question_text_is_between_the_muted_and_the_text_color() {
        install_palette(Palette::graphite());
        assert_eq!(body_color(), egui::Color32::from_rgb(0xc7, 0xc7, 0xc7));
        install_palette(Palette::tokyo_night());
        assert_eq!(body_color(), egui::Color32::from_rgb(0xb1, 0xbb, 0xe5));
        install_palette(Palette::graphite());
    }
}
