//! The Questions tab: the groups waiting for the person (and those already answered) on the
//! left, the selected group's card on the right.

use egui::{RichText, Ui};

use super::card::{CardView, group_card};
use super::{GroupState, QuestionGroup, QuestionsState, groups};
use crate::core_client::cache::Cache;
use crate::core_client::shell::Effect;
use crate::theme::text::{h3, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::empty_state;

/// Draws the tab. `connected` is whether the core is reachable.
pub(in crate::core_client) fn show(
    ui: &mut Ui,
    state: &mut QuestionsState,
    cache: &Cache,
    connected: bool,
    effects: &mut Vec<Effect>,
) {
    state.forget_settled(cache);
    let all = groups(cache);
    let visible: Vec<&QuestionGroup<'_>> = all
        .iter()
        .filter(|g| g.state() != GroupState::Partial || g.members.iter().any(|q| q.is_pending()))
        .collect();
    if visible.is_empty() {
        empty_state(
            ui,
            "No questions",
            "Questions an agent asks you appear here, one card for each time it asks.",
            None,
        );
        return;
    }
    // The selection survives while its group is listed; otherwise the oldest open one.
    let selected = state
        .selected()
        .and_then(|id| visible.iter().find(|g| g.id.as_str() == id))
        .or_else(|| {
            visible
                .iter()
                .find(|g| g.state() != GroupState::Answered)
                .or_else(|| visible.first())
        })
        .copied()
        .map(|g| g.id.clone());
    egui::Panel::left("questions-list")
        .resizable(true)
        .default_size(240.0)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("questions-list-scroll")
                .show(ui, |ui| {
                    list_section(ui, state, cache, &visible, selected.as_ref(), false);
                    list_section(ui, state, cache, &visible, selected.as_ref(), true);
                });
        });
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.inner_margin(SP_2))
        .show(ui, |ui| {
            let Some(group) = selected
                .as_ref()
                .and_then(|id| visible.iter().find(|g| g.id == id))
            else {
                return;
            };
            egui::ScrollArea::vertical()
                .id_salt(("questions-detail", group.id.as_str()))
                .auto_shrink([false, false])
                .show(ui, |ui| match group.state() {
                    GroupState::Answered => answered_view(ui, group),
                    _ => {
                        let view = CardView {
                            cache,
                            connected,
                            details: false,
                        };
                        group_card(ui, state, group, &view, effects);
                    }
                });
        });
}

fn list_section(
    ui: &mut Ui,
    state: &mut QuestionsState,
    cache: &Cache,
    visible: &[&QuestionGroup<'_>],
    selected: Option<&workbench_protocol::ids::QuestionGroupId>,
    answered: bool,
) {
    let rows: Vec<&&QuestionGroup<'_>> = visible
        .iter()
        .filter(|g| (g.state() == GroupState::Answered) == answered)
        .collect();
    if rows.is_empty() {
        return;
    }
    ui.label(h3(if answered { "Sent" } else { "Unanswered" }));
    for group in rows {
        let is_selected = selected == Some(group.id);
        let ready = state.filled(group);
        let size = group.members.len();
        let mut meta = Vec::new();
        if let Some(thread) = cache
            .threads
            .get(group.thread().as_str())
            .filter(|thread| thread.lane)
        {
            meta.push(format!("Lane: {}", thread.title));
        } else {
            meta.push("This conversation".to_owned());
        }
        if group.members[0].routed_by_lead {
            meta.push("via lead".to_owned());
        }
        if answered {
            meta.push(format!("{size}/{size} sent"));
        } else {
            meta.push(format!("{ready}/{size} typed"));
            if group.blocking() {
                meta.push("Blocking".to_owned());
            }
        }
        let response = ui
            .add(
                egui::Button::selectable(
                    is_selected,
                    format!("{}\n{}", group.title(), meta.join(" · ")),
                )
                .wrap(),
            )
            .on_hover_text(group.title());
        if response.clicked() {
            state.select(group.id);
        }
    }
    ui.add_space(SP_2);
}

/// A group already answered: each question with the answer that was sent for it.
fn answered_view(ui: &mut Ui, group: &QuestionGroup<'_>) {
    ui.add(egui::Label::new(RichText::new(group.title()).strong()).wrap());
    for question in &group.members {
        ui.add_space(SP_2);
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "{}/{} {}",
                    question.group.index + 1,
                    question.group.size,
                    question.heading
                ))
                .strong(),
            )
            .wrap(),
        );
        ui.add(egui::Label::new(&question.body).wrap());
        if let Some(answer) = &question.answer {
            ui.add(egui::Label::new(muted(format!("Answer: {}", answer.text))).wrap());
        }
    }
}
