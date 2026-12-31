//! What the person had typed for a question that another one replaced. The text is never
//! carried into the new answer by itself: it is shown read-only under the new question, a typed
//! one can be copied by an explicit press, and a picked option is only named.

use egui::{RichText, Ui};
use workbench_protocol::ids::QuestionGroupId;
use workbench_protocol::views::QuestionView;

use super::{GroupState, QuestionGroup, QuestionsState, groups};
use crate::core_client::cache::{Cache, OldQuestions};
use crate::core_client::connection::Action;
use crate::core_client::shell::Effect;
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::{ghost, soft_frame};

pub(super) const HEADING: &str = "Your draft for the earlier question · read-only · not sent";
pub(super) const COPY: &str = "Copy to reply";
pub(super) const COPIED: &str = "Copied from your earlier draft — review it, then send";
pub(super) const UNCLEAR: &str = "origin unclear";

/// The question `question` of `group` as this window can still see it: in the cache, else in
/// what was read for the replaced group.
fn view<'a>(cache: &'a Cache, group: &str, question: &str) -> Option<&'a QuestionView> {
    cache
        .questions
        .get(question)
        .or_else(|| match cache.old_questions.get(group)? {
            OldQuestions::Loaded(found) => found.iter().find(|q| q.id.as_str() == question),
            OldQuestions::Failed(_) => None,
        })
}

/// The group that replaced `group`, as any view of `group` names it.
pub(super) fn successor<'a>(cache: &'a Cache, group: &str) -> Option<&'a QuestionGroupId> {
    let cached = cache
        .questions
        .values()
        .find(|q| q.group.id.as_str() == group && q.group.superseded_by.is_some());
    cached
        .or_else(|| match cache.old_questions.get(group)? {
            OldQuestions::Loaded(found) => found.iter().find(|q| q.group.superseded_by.is_some()),
            OldQuestions::Failed(_) => None,
        })
        .and_then(|q| q.group.superseded_by.as_ref())
}

/// The groups whose drafts are still of use: those not answered, those a listed unanswered
/// group replaced, and those whose successor has not fully arrived. Once the successor is
/// answered, what it replaced has no use left.
pub(super) fn retained<'a>(cache: &Cache, held: impl Iterator<Item = &'a str>) -> Vec<String> {
    let all = groups(cache);
    let state = |id: &str| all.iter().find(|g| g.id.as_str() == id).map(|g| g.state());
    let replacers = |old: &str| {
        all.iter()
            .filter(|g| {
                g.members.iter().any(|q| {
                    q.group
                        .replaces
                        .as_ref()
                        .is_some_and(|replaced| replaced.group.as_str() == old)
                })
            })
            .map(|g| g.state())
            .collect::<Vec<_>>()
    };
    held.filter(|id| {
        let replacers = replacers(id);
        let successor = successor(cache, id).map(|next| state(next.as_str()));
        if replacers.contains(&GroupState::Answered)
            || successor == Some(Some(GroupState::Answered))
        {
            return false;
        }
        state(id).is_some_and(|state| state != GroupState::Answered)
            || !replacers.is_empty()
            || matches!(successor, Some(None | Some(GroupState::Partial)))
    })
    .map(str::to_owned)
    .collect()
}

/// Where an old draft came from.
enum Origin {
    Picked(String),
    Typed,
    Unclear,
}

impl QuestionsState {
    /// The groups with a draft that `group` replaced.
    fn replaced_by(&self, cache: &Cache, group: &QuestionGroup<'_>) -> Vec<String> {
        let mut found: Vec<String> = self
            .drafts
            .keys()
            .map(|(old, _)| old.clone())
            .filter(|old| old != group.id.as_str())
            .filter(|old| {
                group.members.iter().any(|q| {
                    q.group
                        .replaces
                        .as_ref()
                        .is_some_and(|replaced| replaced.group.as_str() == old)
                }) || successor(cache, old) == Some(group.id)
            })
            .collect();
        found.dedup();
        found
    }

    fn origin(&self, cache: &Cache, key: &(String, String), draft: &str) -> Origin {
        let Some(&picked) = self.picked.get(key) else {
            return Origin::Typed;
        };
        match view(cache, &key.0, &key.1) {
            Some(question) => match question.options.get(picked) {
                Some(label) if label == draft => Origin::Picked(label.clone()),
                _ => Origin::Unclear,
            },
            // The options are not to be seen: the draft is what was picked.
            None => Origin::Picked(draft.to_owned()),
        }
    }

    /// The read of a replaced group could not be queued: the next frame asks again.
    pub(in crate::core_client) fn old_questions_not_sent(&mut self, group: &QuestionGroupId) {
        self.old_asked.remove(group.as_str());
    }

    fn want_old_questions(
        &mut self,
        ui: &Ui,
        cache: &Cache,
        group: &QuestionGroup<'_>,
        old: &str,
        effects: &mut Vec<Effect>,
    ) {
        let unseen = self
            .drafts
            .keys()
            .filter(|(held, _)| held == old)
            .any(|(held, question)| view(cache, held, question).is_none());
        if !unseen
            || cache.old_questions.contains_key(old)
            || crate::core_client::reads_held(ui.ctx())
        {
            return;
        }
        let Ok(old) = QuestionGroupId::new(old) else {
            return;
        };
        if self.old_asked.insert(old.to_string()) {
            effects.push(Effect::send(Action::OldQuestions {
                thread: group.thread().clone(),
                group: old,
                projection: self.projection,
            }));
        }
    }

    /// The boxes of the drafts of what `group` replaced, under its answer. `active` is the
    /// question a copy goes to.
    pub(super) fn old_drafts(
        &mut self,
        ui: &mut Ui,
        cache: &Cache,
        group: &QuestionGroup<'_>,
        active: usize,
        effects: &mut Vec<Effect>,
    ) {
        for old in self.replaced_by(cache, group) {
            self.want_old_questions(ui, cache, group, &old, effects);
            let mut drafts: Vec<((String, String), String)> = self
                .drafts
                .iter()
                .filter(|((held, _), draft)| *held == old && !draft.trim().is_empty())
                .map(|(key, draft)| (key.clone(), draft.clone()))
                .collect();
            drafts.sort_by_key(|((group, question), _)| {
                view(cache, group, question).map_or(u32::MAX, |q| q.group.index)
            });
            for (key, draft) in drafts {
                self.old_draft(ui, cache, group, active, &key, &draft);
            }
        }
        if self.copied.contains(group.id.as_str()) {
            ui.add(egui::Label::new(muted(COPIED)).wrap());
        }
    }

    fn old_draft(
        &mut self,
        ui: &mut Ui,
        cache: &Cache,
        group: &QuestionGroup<'_>,
        active: usize,
        key: &(String, String),
        draft: &str,
    ) {
        soft_frame(palette().SURFACE_RAISED).show(ui, |ui| {
            ui.add(egui::Label::new(muted(icons::with_icon(icons::LOCK, HEADING))).wrap());
            if let Some(question) = view(cache, &key.0, &key.1) {
                ui.add(egui::Label::new(muted(question.body.as_str())).truncate());
            }
            let typed = match self.origin(cache, key, draft) {
                Origin::Picked(label) => {
                    ui.add(egui::Label::new(format!("Chose: {label}")).wrap());
                    false
                }
                Origin::Typed => {
                    ui.add(egui::Label::new(RichText::new(draft)).wrap());
                    true
                }
                Origin::Unclear => {
                    ui.add(egui::Label::new(RichText::new(draft)).wrap());
                    ui.add(egui::Label::new(muted(UNCLEAR)).wrap());
                    false
                }
            };
            ui.horizontal_wrapped(|ui| {
                if typed && ui.button(COPY).clicked() {
                    let question = group.members[active].id.to_string();
                    let new = (group.id.to_string(), question);
                    self.picked.remove(&new);
                    let reply = self.drafts.entry(new).or_default();
                    if !reply.is_empty() {
                        reply.push('\n');
                    }
                    reply.push_str(draft);
                    self.copied.insert(group.id.to_string());
                    ui.ctx().request_repaint();
                }
                if ui.add(ghost("Dismiss")).clicked() {
                    self.drafts.remove(key);
                    self.picked.remove(key);
                    ui.ctx().request_repaint();
                }
            });
        });
        ui.add_space(SP_1);
    }
}
