//! The Inbox: what waits for the person in every conversation at once, the questions and the
//! tool approvals, each under a link to its conversation. The desktop has a Questions tab for
//! the questions and the approvals only inside their conversations; the Web, where one screen
//! shows one conversation, adds this one.
use egui::{RichText, Ui};
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::views::ApprovalState;

use crate::core_client::cache::Cache;
use crate::core_client::conversation::{self, ConversationPane};
use crate::core_client::features::{Navigation, Selection};
use crate::core_client::questions::{self, GroupState, card::CardView, card::group_card};
use crate::core_client::shell::Effect;
use crate::theme::text::h3;
use crate::theme::tokens::*;
use crate::theme::widgets::{empty_state, ghost};

/// How many questions and approvals wait, for the buttons that open the Inbox.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub questions: usize,
    pub approvals: usize,
}

impl Counts {
    pub fn total(self) -> usize {
        self.questions + self.approvals
    }
}

/// The question groups the person may answer, and the tool approvals that wait for a decision.
pub fn counts(cache: &Cache) -> Counts {
    Counts {
        questions: open_groups(cache).len(),
        approvals: pending_approvals(cache).len(),
    }
}

fn open_groups(cache: &Cache) -> Vec<questions::QuestionGroup<'_>> {
    questions::groups(cache)
        .into_iter()
        .filter(|group| {
            group.state() != GroupState::Answered && group.members.iter().any(|q| q.is_pending())
        })
        .collect()
}

fn pending_approvals(cache: &Cache) -> Vec<&workbench_protocol::views::ApprovalView> {
    cache
        .approvals
        .values()
        .filter(|approval| approval.state == ApprovalState::Pending)
        .collect()
}

/// The questions and approvals that wait on each project, for the badges of the projects list.
pub fn by_project(cache: &Cache) -> std::collections::BTreeMap<ProjectId, Counts> {
    let mut by_project: std::collections::BTreeMap<ProjectId, Counts> = Default::default();
    let project_of = |thread: &ThreadId| {
        cache
            .threads
            .get(thread.as_str())
            .map(|summary| summary.project.clone())
    };
    for group in open_groups(cache) {
        if let Some(project) = project_of(group.thread()) {
            by_project.entry(project).or_default().questions += 1;
        }
    }
    for approval in pending_approvals(cache) {
        if let Some(project) = project_of(&approval.thread) {
            by_project.entry(project).or_default().approvals += 1;
        }
    }
    by_project
}

/// Draws the Inbox. A press on a conversation's link is returned as the selection to make.
pub(in crate::core_client) fn show(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    cache: &Cache,
    connected: bool,
    selection: &Selection,
    effects: &mut Vec<Effect>,
) -> Option<Navigation> {
    pane.questions.forget_settled(cache);
    let groups = open_groups(cache);
    let approvals = pending_approvals(cache);
    let mut navigation = None;
    let touch = super::compact(ui.ctx());
    egui::ScrollArea::vertical()
        .id_salt("web-inbox")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            questions::card::legacy_notice(ui, cache, None);
            if groups.is_empty() && approvals.is_empty() {
                empty_state(
                    ui,
                    "Nothing needs you",
                    "Questions and approvals from every conversation appear here.",
                    None,
                );
                return;
            }
            if !groups.is_empty() {
                ui.label(h3(format!("Questions · {}", groups.len())));
                for group in &groups {
                    let view = CardView {
                        cache,
                        connected,
                        details: false,
                        place: "inbox",
                        selected: selection.project.as_ref().zip(selection.thread.as_ref()),
                    };
                    if let Some(link) = thread_link(ui, cache, group.thread(), touch) {
                        navigation.get_or_insert(link);
                    }
                    group_card(
                        ui,
                        &mut pane.questions,
                        group,
                        &view,
                        questions::card::Fit::Content,
                        effects,
                    );
                    ui.add_space(SP_2);
                }
            }
            if !approvals.is_empty() {
                ui.label(h3(format!("Approvals · {}", approvals.len())));
                for approval in approvals {
                    if let Some(link) = thread_link(ui, cache, &approval.thread, touch) {
                        navigation.get_or_insert(link);
                    }
                    conversation::inbox_approval(ui, pane, cache, connected, approval, effects);
                    ui.add_space(SP_2);
                }
            }
        });
    navigation
}

/// The conversation's title as a link that opens it.
fn thread_link(ui: &mut Ui, cache: &Cache, thread: &ThreadId, touch: bool) -> Option<Navigation> {
    let summary = cache.threads.get(thread.as_str());
    let title = summary.map_or_else(|| thread.to_string(), |summary| summary.title.clone());
    let height = if touch { TOUCH_TARGET } else { ROW_DENSE };
    let response = ui.add_sized(
        [ui.available_width(), height],
        ghost(RichText::new(format!("{title} ›"))).wrap(),
    );
    response
        .clicked()
        .then(|| {
            summary.map(|summary| Navigation::SelectThread {
                project: summary.project.clone(),
                thread: summary.id.clone(),
            })
        })
        .flatten()
}
