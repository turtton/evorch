//! A Cancel the person pressed: shown on its row at once, and kept until what the core
//! says, and a read made after that, settle it. Nothing here sends a command twice.
//!
//! This outlives the selection and the connection (`Model::reset`): the answer of a sent
//! Cancel can come after both changed (`features`, held replies).
use super::{FeatureReply, Target};
use std::collections::BTreeMap;
use workbench_protocol::{
    commands::CommandResult,
    conversation::{self, ConversationReply, ConversationResult},
    ids::ReminderId,
    queries::QueryReply,
};

#[derive(Default)]
pub(super) struct Cancels {
    /// The unsettled Cancel of a conversation; there is at most one in each.
    open: BTreeMap<Target, Cancel>,
    /// Sent Cancels whose final answer has not come, by tag, with their reminder's text.
    sent: BTreeMap<u64, (Target, String)>,
    /// Why a Cancel did not happen, until the next change asked for there.
    notes: BTreeMap<Target, String>,
}

struct Cancel {
    /// The row pressed; the rows of a recurring reminder share their management id.
    row: ReminderId,
    id: ReminderId,
    body: String,
    stage: Stage,
}

#[derive(Clone, Copy)]
enum Stage {
    /// Not sent yet.
    Queued,
    Sent(u64),
    /// The answer came, or was lost: the reminders are read again.
    Checking {
        tag: u64,
        unknown: bool,
        read: Read,
    },
}

/// The read, made after the answer, that settles a Cancel.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    Wanted,
    /// The first page of upcoming reminders.
    List(u64),
    /// The row is not on the first page, which is not the whole list: the registration is
    /// asked whether anything of it is still undelivered.
    TemplateWanted,
    Template(u64),
    /// The next successful read, or Retry, settles it.
    Failed,
}

impl Cancels {
    pub(super) fn press(&mut self, target: Target, row: ReminderId, id: ReminderId, body: &str) {
        self.notes.remove(&target);
        let mut short: String = body.chars().take(60).collect();
        if short.len() < body.len() {
            short.push('…');
        }
        self.open.insert(
            target,
            Cancel {
                row,
                id,
                body: short,
                stage: Stage::Queued,
            },
        );
    }

    pub(super) fn is_open(&self, target: &Target) -> bool {
        self.open.contains_key(target)
    }

    /// What a row shows in place of its Cancel button.
    pub(super) fn mark(&self, target: &Target, row: &ReminderId) -> Option<&'static str> {
        let cancel = self.open.get(target).filter(|c| &c.row == row)?;
        Some(match cancel.stage {
            Stage::Checking { unknown: true, .. } => "Cancel unconfirmed…",
            _ => "Cancelling…",
        })
    }

    pub(super) fn note(&self, target: &Target) -> Option<&str> {
        self.notes.get(target).map(String::as_str)
    }

    pub(super) fn clear_note(&mut self, target: &Target) {
        self.notes.remove(target);
    }

    pub(super) fn read_failed(&self, target: &Target) -> bool {
        matches!(
            self.open.get(target).map(|c| c.stage),
            Some(Stage::Checking {
                read: Read::Failed,
                ..
            })
        )
    }

    /// The Cancel of `target` to send now, under `tag`.
    pub(super) fn send(&mut self, target: &Target, tag: &mut u64) -> Option<ReminderId> {
        let cancel = self.open.get_mut(target)?;
        if !matches!(cancel.stage, Stage::Queued) {
            return None;
        }
        *tag += 1;
        cancel.stage = Stage::Sent(*tag);
        self.sent
            .insert(*tag, (target.clone(), cancel.body.clone()));
        Some(cancel.id.clone())
    }

    /// The selection or the connection changed: what never left is dropped, and a read in
    /// flight will not be answered, so it is wanted again.
    pub(super) fn restart(&mut self) {
        let notes = &mut self.notes;
        self.open.retain(|target, cancel| match &mut cancel.stage {
            Stage::Queued => {
                notes.insert(
                    target.clone(),
                    format!("Not cancelled: “{}” was not sent", cancel.body),
                );
                false
            }
            Stage::Checking { read, .. } => {
                *read = Read::Wanted;
                true
            }
            Stage::Sent(_) => true,
        });
    }

    pub(super) fn owns(&self, tag: u64) -> bool {
        self.sent.contains_key(&tag)
            || self.open.values().any(
                |c| matches!(c.stage, Stage::Checking { read: Read::Template(t), .. } if t == tag),
            )
    }

    /// The reply to an owned tag. Returns the conversation whose reminders are to be read.
    pub(super) fn reply(&mut self, tag: u64, reply: FeatureReply) -> Option<Target> {
        let Some((target, body)) = self.sent.get(&tag).cloned() else {
            return self.template_answered(tag, reply);
        };
        // A later Cancel of the same conversation is not touched by this answer.
        let current = self.open.get_mut(&target).filter(|c| match c.stage {
            Stage::Sent(t) | Stage::Checking { tag: t, .. } => t == tag,
            Stage::Queued => false,
        });
        let check = |unknown| Stage::Checking {
            tag,
            unknown,
            read: Read::Wanted,
        };
        match reply {
            FeatureReply::Command(Ok(reply))
                if matches!(
                    reply.result.as_deref(),
                    Some(CommandResult::Conversation(
                        ConversationResult::ReminderCancelled { .. }
                    ))
                ) =>
            {
                self.sent.remove(&tag);
                if let Some(cancel) = current {
                    cancel.stage = check(false);
                }
                // A read may have said it was still scheduled before this answer came.
                self.notes.remove(&target);
            }
            FeatureReply::Command(Err(error)) if !error.outcome_unknown => {
                self.sent.remove(&tag);
                if current.is_some() {
                    self.open.remove(&target);
                }
                self.notes.insert(
                    target.clone(),
                    format!("Not cancelled: “{body}”: {}", error.message),
                );
            }
            reply => {
                // Only a lost reply is followed by the outcome, under the same tag.
                if !matches!(&reply, FeatureReply::Command(Err(_))) {
                    self.sent.remove(&tag);
                }
                if let Some(cancel) = current {
                    cancel.stage = check(true);
                }
            }
        }
        Some(target)
    }

    /// The first page of upcoming reminders of `target` is being read under `tag`.
    pub(super) fn list_read(&mut self, target: &Target, tag: u64) {
        if let Some(Cancel {
            stage: Stage::Checking { read, .. },
            ..
        }) = self.open.get_mut(target)
        {
            *read = Read::List(tag);
        }
    }

    pub(super) fn list_answered(
        &mut self,
        target: &Target,
        tag: u64,
        page: Option<&conversation::ReminderPage>,
    ) {
        let Some(cancel) = self.open.get_mut(target) else {
            return;
        };
        let Stage::Checking { read, .. } = &mut cancel.stage else {
            return;
        };
        if *read != Read::List(tag) {
            return;
        }
        let Some(page) = page else {
            *read = Read::Failed;
            return;
        };
        let listed = page
            .reminders
            .items
            .iter()
            .any(|r| r.management_id == cancel.id && r.state.is_undelivered());
        if listed {
            self.settle(target, true);
        } else if page.reminders.next_cursor.is_none() {
            self.settle(target, false);
        } else {
            *read = Read::TemplateWanted;
        }
    }

    /// The registration to ask about, under `tag`, when the list did not settle it.
    pub(super) fn template_read(&mut self, target: &Target, tag: &mut u64) -> Option<ReminderId> {
        let cancel = self.open.get_mut(target)?;
        let Stage::Checking { read, .. } = &mut cancel.stage else {
            return None;
        };
        if *read != Read::TemplateWanted {
            return None;
        }
        *tag += 1;
        *read = Read::Template(*tag);
        Some(cancel.id.clone())
    }

    fn template_answered(&mut self, tag: u64, reply: FeatureReply) -> Option<Target> {
        let (target, cancel) = self.open.iter_mut().find(
            |(_, c)| matches!(c.stage, Stage::Checking { read: Read::Template(t), .. } if t == tag),
        )?;
        let target = target.clone();
        match reply {
            FeatureReply::Query(Ok(QueryReply::Conversation(
                ConversationReply::ReminderTemplate(template),
            ))) => self.settle(&target, template.active),
            _ => {
                if let Stage::Checking { read, .. } = &mut cancel.stage {
                    *read = Read::Failed;
                }
            }
        }
        None
    }

    /// A read made after the answer said whether the reminder is still scheduled.
    fn settle(&mut self, target: &Target, still_scheduled: bool) {
        if let Some(cancel) = self.open.remove(target)
            && still_scheduled
            && matches!(cancel.stage, Stage::Checking { unknown: true, .. })
        {
            self.notes.insert(
                target.clone(),
                format!("Cancel not confirmed: “{}” is still scheduled", cancel.body),
            );
        }
    }

    /// Read again after a failed read.
    pub(super) fn retry(&mut self, target: &Target) {
        if let Some(Cancel {
            stage: Stage::Checking { read, .. },
            ..
        }) = self.open.get_mut(target)
        {
            *read = Read::Wanted;
        }
    }
}
