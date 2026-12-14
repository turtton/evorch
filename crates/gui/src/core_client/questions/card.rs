//! The card that shows one question group and takes its answers: the same card in the
//! conversation (above the composer) and in the Questions tab.

use egui::{Key, RichText, Ui};
use workbench_protocol::commands::{AnswerUserQuestionGroup, Command, QuestionGroupAnswer};
use workbench_protocol::namespaces::QuestionsCommand;
use workbench_protocol::views::{QuestionContextPlacement, QuestionContextReport};

use super::{GroupState, MAX_ANSWER_BYTES, QuestionGroup, QuestionsState, valid_answer};
use crate::core_client::cache::{Cache, QuestionContext};
use crate::core_client::connection::Action;
use crate::core_client::shell::{CoreTab, Effect};
use crate::panes::transcript_widgets::request_card;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::ghost;

/// What a card needs to know besides the group.
pub(in crate::core_client) struct CardView<'a> {
    pub cache: &'a Cache,
    pub connected: bool,
    /// The conversation's card has a Details button that opens the Questions tab on this
    /// group; the tab's own card has none.
    pub details: bool,
    /// Where the card is drawn (`conversation`, `inbox`, `questions`): the page's element for its
    /// answer is named by it, since the same group may be drawn in two places at once. Unlike the
    /// place of the card in the layout, it is the same in one column and in the dock.
    pub place: &'static str,
}

/// Draws the card of an open group. Sends nothing by itself: the Send button pushes one
/// effect carrying every answer, and only when every question has a valid one.
pub(in crate::core_client) fn group_card(
    ui: &mut Ui,
    state: &mut QuestionsState,
    group: &QuestionGroup<'_>,
    view: &CardView<'_>,
    effects: &mut Vec<Effect>,
) {
    if !crate::core_client::reads_held(ui.ctx()) {
        state.want_context(view.cache, group, effects);
    }
    let gid = group.id.as_str().to_owned();
    let size = group.members.len();
    let active = state.active.get(&gid).copied().unwrap_or(0).min(size - 1);
    let current = group.members[active];
    let context = view.cache.question_contexts.get(&gid);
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
                ui.horizontal(|ui| {
                    ui.label(muted(origin_line(view.cache, group, state)));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if view.details && ui.add(ghost("Question details")).clicked() {
                            state.select(group.id);
                            effects.push(Effect::Open(CoreTab::Questions));
                        }
                    });
                });
                ui.add(egui::Label::new(RichText::new(group.title()).strong()).wrap());
                if let Some(note) = &group.members[0].lead_note {
                    ui.add(egui::Label::new(muted(format!("Note from the lead: {note}"))).wrap());
                }
                context_lines(ui, context, state.context_requested(group.id), false);
                heading_tabs(ui, state, group, active);
                ui.add(egui::Label::new(RichText::new(&current.body)).wrap());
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
                if sent {
                    sent_answer(ui, current);
                } else {
                    answer_input(ui, state, group, view.place, active, size);
                    over_limit_note(ui, state.draft(group.id.as_str(), current.id.as_str()));
                    send_row(ui, state, group, view, active, effects);
                }
                context_lines(ui, context, state.context_requested(group.id), true);
            },
        );
    });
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
            if ui
                .add(egui::Button::selectable(slot == active, label))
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
    for option in &question.options {
        let draft = state.draft_mut(gid, qid);
        if ui
            .add(egui::Button::selectable(draft == option, option).wrap())
            .clicked()
        {
            *draft = option.clone();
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
    let draft = state.draft_mut(gid, qid);
    if crate::core_client::web_shell::is_web(ui.ctx()) {
        // The draft is the group's; the page's element and the sheet belong to the place the card is
        // drawn in, as the conversation and the Inbox may show the same question at once.
        crate::core_client::web_shell::edit_through_sheet(
            ui,
            &format!("answer:{place}:{gid}:{qid}"),
            "Answer",
            "Type an answer (free text or pick an option)",
            draft,
        );
        return;
    }
    ui.add(
        egui::TextEdit::multiline(draft)
            .id(input_id)
            .hint_text("Type an answer (free text or pick an option)")
            .desired_width(f32::INFINITY)
            .desired_rows(2),
    );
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
    let sent = state.sent.contains_key(group.id.as_str());
    // The open question is answered but others are not: the way on is the next unanswered
    // question, not a Send that is refused.
    if !sent && let Some(next) = next_unanswered(state, group, active) {
        ui.horizontal(|ui| {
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
    ui.horizontal(|ui| {
        let button = ui
            .add_enabled(
                reason.is_none(),
                egui::Button::new(if size == 1 {
                    "Send answer"
                } else {
                    "Send answers"
                }),
            )
            .on_disabled_hover_text(reason.as_deref().unwrap_or_default());
        ui.label(muted(format!("{filled}/{size} answers ready")));
        if button.clicked() && reason.is_none() {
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
}

/// The lane's reports around the group: those from before it was asked above the question,
/// those from after below it. Nothing is drawn for a group without reports; a read that
/// failed says so and leaves the question answerable.
fn context_lines(ui: &mut Ui, context: Option<&QuestionContext>, requested: bool, after: bool) {
    match context {
        Some(QuestionContext::Loaded(found)) => {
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
            ui.label(muted(if after {
                "Reported after the questions"
            } else {
                "Reported before the questions"
            }));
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
            }
        }
        Some(QuestionContext::Failed(reason)) if !after => {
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

/// The oldest open group and a count of the rest, above the band of the queue, goal and plan
/// and the composer. Answering the oldest brings up the next. The rest can be listed to answer
/// them first.
pub(in crate::core_client) fn dock(
    ui: &mut Ui,
    state: &mut QuestionsState,
    view: &CardView<'_>,
    groups: &[QuestionGroup<'_>],
    max_height: f32,
    effects: &mut Vec<Effect>,
) {
    let Some(oldest) = groups.first() else {
        return;
    };
    let compact = crate::core_client::web_shell::compact(ui.ctx());
    // The panel around this is as tall as the last frame's card, which the scroll area would
    // otherwise take as its limit and never grow past; room for the scroll area and the
    // button under it.
    let spacing = ui.spacing();
    if !compact {
        ui.set_max_height(max_height + spacing.interact_size.y + spacing.item_spacing.y);
    }
    let rest = groups.len() - 1;
    let expanded = state.expanded;
    let shown = if expanded {
        groups
    } else {
        std::slice::from_ref(oldest)
    };
    // Collapsed, the area is the oldest group's: its scroll offset must not carry over to
    // the next group once this one is answered, which starts at its own title.
    let scroll_key = if expanded {
        (oldest.thread().as_str(), None)
    } else {
        (oldest.thread().as_str(), Some(oldest.id.as_str()))
    };
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(("question-dock", scroll_key))
        .max_height(max_height)
        .auto_shrink([false, true]);
    if compact {
        // The default minimum scroll viewport (64 points) can exceed the panel when
        // the keyboard is up. A larger virtual viewport makes the last rows unreachable.
        scroll = scroll.min_scrolled_height(0.0);
    }
    scroll.show(ui, |ui| {
        for group in shown {
            group_card(ui, state, group, view, effects);
        }
        if compact {
            show_more(ui, state, rest);
        }
    });
    if !compact {
        show_more(ui, state, rest);
    }
}

fn show_more(ui: &mut Ui, state: &mut QuestionsState, rest: usize) {
    if rest > 0 {
        let label = if state.expanded {
            "Show the oldest question only".to_owned()
        } else {
            format!("{rest} more question(s) waiting")
        };
        if ui.add(ghost(label)).clicked() {
            state.expanded = !state.expanded;
        }
    }
}
