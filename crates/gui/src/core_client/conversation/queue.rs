//! The queue of follow-ups above the composer with its Edit, Restore and Withdraw buttons,
//! and the "Re-attach" hint of a restored input (ADR 0045 E7).
//!
//! Edit and Restore only start an operation in the execution feature
//! (`features/execution/queued_input.rs`); what it finds is applied to the composer here,
//! once per frame ([`settle`]), and only to a composer that still looks as it did when the
//! button was pressed.
use std::collections::BTreeMap;

use egui::{RichText, Ui};
use workbench_protocol::handshake::Capability;
use workbench_protocol::namespaces::ConversationCommand;
use workbench_protocol::{commands::*, ids::*, views::*};

use super::{ConversationIo, ConversationPane};
use crate::core_client::attachments::ClientAttachmentDraft;
use crate::core_client::cache::ReceiptRead;
use crate::core_client::connection::Action;
use crate::core_client::features::FeatureId;
use crate::core_client::features::execution::queued_input::{
    Guard, Intent, Kind, Poll, Polled, QueueView, Request, Stage,
};
use crate::core_client::shell::Effect;
use crate::core_client::{Draft, Shared, enqueue};
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::{accessible, ghost, icon_text};

/// What a restored input carried that the person has to attach again. Attachments are
/// never given back by the core: only how many there were.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reattach {
    pub images: u32,
    pub files: u32,
}

impl Reattach {
    pub fn from_counts(image_count: u32, attachment_count: u32) -> Self {
        Self {
            images: image_count,
            files: attachment_count.saturating_sub(image_count),
        }
    }

    /// What is still missing given the files of the composer: a file of another kind does
    /// not stand in for an image.
    pub fn remaining(&self, selected_images: usize, selected_files: usize) -> Self {
        let left =
            |need: u32, have: usize| need.saturating_sub(u32::try_from(have).unwrap_or(u32::MAX));
        Self {
            images: left(self.images, selected_images),
            files: left(self.files, selected_files),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.images == 0 && self.files == 0
    }
}

fn is_image(file: &ClientAttachmentDraft) -> bool {
    file.file.media_type.starts_with("image/")
}

fn plural(count: u32, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// How the composer of `thread` looks now: what an Edit or Restore compares against, taken
/// when the operation starts and again right before each of its side effects.
pub(in crate::core_client) fn guard_of(
    thread: &ThreadId,
    drafts: &BTreeMap<String, Draft>,
    files: &BTreeMap<String, Vec<ClientAttachmentDraft>>,
    loading: &BTreeMap<String, usize>,
    epochs: &BTreeMap<String, u64>,
) -> Guard {
    let key = thread.as_str();
    Guard {
        thread: thread.clone(),
        draft_revision: drafts.get(key).map_or(0, |draft| draft.revision),
        files: files
            .get(key)
            .into_iter()
            .flatten()
            .map(|file| file.id.clone())
            .collect(),
        loading: loading.get(key).copied().unwrap_or(0),
        attachments: epochs.get(key).copied().unwrap_or(0),
    }
}

/// What a button of the queue puts in its request: the guard is taken when the press is
/// applied (see [`start`]), not when the row was drawn.
fn unguarded(thread: &ThreadId) -> Guard {
    Guard {
        thread: thread.clone(),
        draft_revision: 0,
        files: Vec::new(),
        loading: 0,
        attachments: 0,
    }
}

/// The press of Edit or Restore, applied with the composer as it is now.
pub(in crate::core_client) fn start(shared: &mut Shared, intent: Intent) {
    let Shared {
        drafts,
        attachment_drafts,
        loading_attachments,
        attachment_epochs,
        features,
        ..
    } = shared;
    let intent = match intent {
        Intent::Start(mut request) => {
            request.guard = guard_of(
                &request.thread,
                drafts,
                attachment_drafts,
                loading_attachments,
                attachment_epochs,
            );
            Intent::Start(request)
        }
        other => other,
    };
    if let Some(execution) = features.execution_mut() {
        execution.queue_intent(intent);
    }
}

/// Record each navigation, even if another navigation returns to the same thread this frame.
pub(in crate::core_client) fn selected(shared: &mut Shared, selected: Option<&ThreadId>) {
    if let Some(execution) = shared.features.execution_mut() {
        execution.queue_selected(selected);
    }
}

fn send_withdrawal(
    tx: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut Shared,
    selected: Option<&ThreadId>,
) {
    if !shared
        .features
        .is_shown(FeatureId::Execution, shared.connected, &shared.capabilities)
    {
        return;
    }
    let can_read = shared.capabilities.contains(&Capability::InputReceipts);
    let Some(execution) = shared.features.execution_mut() else {
        return;
    };
    if let Some(action) = execution.queue_withdrawal(can_read, selected, |thread| {
        guard_of(
            thread,
            &shared.drafts,
            &shared.attachment_drafts,
            &shared.loading_attachments,
            &shared.attachment_epochs,
        )
    }) {
        enqueue(tx, shared, Action::Feature(action));
    }
}

/// Edit and Restore replace the composer, so they wait for an empty one with nothing being
/// sent or read.
fn composer_is_free(io: &ConversationIo<'_>, thread: &ThreadId) -> bool {
    let text_free = io
        .drafts
        .get(thread.as_str())
        .is_none_or(|draft| draft.text.trim().is_empty());
    let files = io
        .attachment_drafts
        .get(thread.as_str())
        .is_some_and(|files| !files.is_empty());
    let loading = io
        .loading_attachments
        .get(thread.as_str())
        .is_some_and(|count| *count > 0);
    text_free && !files && !loading && !io.sending.contains(thread.as_str())
}

/// The "Re-attach N images" line under the attachments of the composer.
pub(super) fn reattach_hint(ui: &mut Ui, io: &ConversationIo<'_>, thread: &ThreadId) {
    let Some(need) = io
        .drafts
        .get(thread.as_str())
        .map(|draft| &draft.reattach)
        .filter(|need| !need.is_empty())
    else {
        return;
    };
    let files = io
        .attachment_drafts
        .get(thread.as_str())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let images = files.iter().filter(|file| is_image(file)).count();
    let left = need.remaining(images, files.len() - images);
    if left.is_empty() {
        return;
    }
    let hints = |ui: &mut Ui| {
        for text in [
            (left.images > 0)
                .then(|| format!("Re-attach {}", plural(left.images, "image", "images"))),
            (left.files > 0).then(|| format!("Re-attach {}", plural(left.files, "file", "files"))),
        ]
        .into_iter()
        .flatten()
        {
            ui.label(muted(text))
                .on_hover_text("Attachments aren't queued. Add them again.");
        }
    };
    if crate::core_client::web_shell::compact(ui.ctx()) {
        ui.horizontal_wrapped(hints);
    } else {
        hints(ui);
    }
}

/// The rows of the queue, the failure of the last Edit or Restore and a failed read of the
/// receipts. Returns what was pressed.
pub(super) fn queue_rows(
    ui: &mut Ui,
    io: &ConversationIo<'_>,
    receipts: &[&InputReceipt],
    thread: &ThreadId,
    view: &QueueView,
) -> Option<Effect> {
    let acts = io.connected && !io.sync_shown;
    let free = composer_is_free(io, thread) && view.busy.is_none() && acts;
    let guard = unguarded(thread);
    let mut pressed = None;
    if let Some(ReceiptRead::Failed(reason)) = io.cache.receipt_read(thread.as_str()) {
        let warning = |ui: &mut Ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Queue unavailable: {reason}"))
                        .size(FONT_SMALL)
                        .color(palette().WARNING_FG),
                )
                .wrap(),
            );
        };
        let retry = |ui: &mut Ui| {
            let button = action_icon(ui, icons::ARROWS_CLOCKWISE, "Retry", io.connected);
            // Off while disconnected: it is still said what the button is.
            button
                .on_hover_text(READ_AGAIN)
                .on_disabled_hover_text(READ_AGAIN)
                .clicked()
        };
        if actions_row(ui, 1, warning, retry) {
            pressed = Some(Effect::send(Action::Receipts(thread.clone())));
        }
    }
    for receipt in receipts {
        ui.vertical(|ui| {
            if let Some(effect) = row(ui, receipt, thread, view, &guard, free, acts) {
                pressed = Some(effect);
            }
            if let Some(preview) = &receipt.preview {
                let line = preview.text.lines().find(|line| !line.trim().is_empty());
                let mut text = line.unwrap_or("").to_owned();
                if preview.truncated
                    || preview
                        .text
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .count()
                        > 1
                {
                    text.push('…');
                }
                let attachments = (preview.attachment_count > 0).then(|| {
                    format!(
                        " [{}]",
                        plural(preview.attachment_count, "attachment", "attachments")
                    )
                });
                ui.add(
                    egui::Label::new(muted(format!("{text}{}", attachments.unwrap_or_default())))
                        .truncate(),
                );
            }
        });
    }
    if receipts
        .iter()
        .any(|receipt| receipt.state == InputReceiptState::Accepted)
    {
        let sooner = ui.button(icons::with_icon(icons::QUEUE, "Send sooner"));
        accessible(&sooner, "Send sooner");
        ui.ctx().accesskit_node_builder(sooner.id, |node| {
            node.set_description(super::SEND_SOONER_ABOUT);
        });
        if sooner.on_hover_text(super::SEND_SOONER_ABOUT).clicked() {
            pressed = Some(super::send_queued_sooner(thread));
        }
    }
    if let Some(failure) = view.failure.as_ref().filter(|f| &f.thread == thread) {
        let message = |ui: &mut Ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(&failure.message)
                        .size(FONT_SMALL)
                        .color(palette().WARNING_FG),
                )
                .wrap(),
            );
        };
        let dismiss = |ui: &mut Ui| {
            action_icon(ui, icons::X, "Dismiss", true)
                .on_hover_text("Dismiss")
                .clicked()
        };
        if actions_row(ui, 1, message, dismiss) {
            pressed = Some(Effect::Queue(Intent::Dismiss));
        }
    }
    pressed
}

const WITHDRAW_HOVER: &str = "Withdraw \u{2014} Remove it from the queue";
const EDIT_HOVER: &str = "Edit \u{2014} Take this follow-up back and put its text in the composer";
const RESTORE_HOVER: &str = "Restore \u{2014} Copy the text to the composer";
const RESTORE_UNKNOWN_HOVER: &str = "Restore \u{2014} Copy the text to the composer. It may already have reached the agent: sending it again can duplicate it.";
const NOT_DELIVERED: &str = "Not delivered \u{2014} the intake could not be verified";
const READ_AGAIN: &str = "Read the queued inputs again";

/// The side of an icon button of a row.
const ICON_SIDE: f32 = ROW_DENSE - SP_1;

/// A frameless icon button named `name` for accessibility. Its hover is the caller's, so the
/// name is not shown a second time as a tooltip of its own.
fn action_icon(ui: &mut Ui, icon: &str, name: &str, enabled: bool) -> egui::Response {
    let response = ui.add_enabled(
        enabled,
        ghost(icon_text(icon)).min_size(egui::vec2(ICON_SIDE, ICON_SIDE)),
    );
    accessible(&response, name);
    response
}

/// `left` at the start of a row and `right` at its end. The width of `count` icon buttons is
/// kept free, so the text on the left wraps before them instead of running under them.
/// Returns what `right` returned.
fn actions_row<R>(
    ui: &mut Ui,
    count: usize,
    left: impl FnOnce(&mut Ui),
    right: impl FnOnce(&mut Ui) -> R,
) -> R {
    ui.horizontal(|ui| {
        let gap = ui.spacing().item_spacing.x;
        let reserved = count as f32 * (ICON_SIDE + gap) + gap;
        ui.scope(|ui| {
            ui.set_max_width((ui.available_width() - reserved).max(0.0));
            left(ui);
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), right)
            .inner
    })
    .inner
}

fn row(
    ui: &mut Ui,
    receipt: &InputReceipt,
    thread: &ThreadId,
    view: &QueueView,
    guard: &Guard,
    free: bool,
    connected: bool,
) -> Option<Effect> {
    let busy = view
        .busy
        .as_ref()
        .filter(|busy| busy.submission == receipt.submission_id);
    let accepted = receipt.state == InputReceiptState::Accepted;
    let withdrawable = accepted.then_some(receipt.run.as_ref()).flatten();
    // A refused input whose words the core does not hold has nothing to restore.
    let restorable = receipt.not_delivered.is_none() || receipt.preview.is_some();
    let icons = match busy {
        Some(_) => 0,
        None if withdrawable.is_some() => 2,
        None if !accepted && restorable => 1,
        None => 0,
    };
    let state = |ui: &mut Ui| {
        let (icon, text, color) = match receipt.state {
            InputReceiptState::Accepted => (icons::QUEUE, "Queued follow-up", palette().TEXT_MUTED),
            InputReceiptState::Dropped => (
                icons::WARNING,
                if receipt.not_delivered.is_some() {
                    NOT_DELIVERED
                } else {
                    "Follow-up dropped"
                },
                palette().WARNING_FG,
            ),
            _ => (
                icons::QUESTION,
                "Follow-up state unknown",
                palette().WARNING_FG,
            ),
        };
        ui.add(
            egui::Label::new(
                RichText::new(icons::with_icon(icon, text))
                    .size(FONT_SMALL)
                    .color(color),
            )
            .wrap(),
        )
        .on_hover_text(receipt.submission_id.as_str());
        if let Some(busy) = busy {
            ui.label(muted(match busy.stage {
                Stage::Reading => "Reading…",
                Stage::TakingBack => "Taking it back…",
            }));
        }
    };
    let actions = |ui: &mut Ui| {
        let editable = receipt.preview.is_some() && receipt.run.is_some();
        let start = |kind| {
            receipt.run.as_ref().map(|run| {
                Effect::Queue(Intent::Start(Request {
                    kind,
                    thread: thread.clone(),
                    submission: receipt.submission_id.clone(),
                    run: run.clone(),
                    guard: guard.clone(),
                }))
            })
        };
        let mut pressed = None;
        if busy.is_some() {
            return pressed;
        }
        // The row runs right to left: what is added first sits at the end.
        if let Some(run) = withdrawable {
            let withdraw = action_icon(ui, icons::X, "Withdraw", connected)
                .on_hover_text(WITHDRAW_HOVER)
                .on_disabled_hover_text(WITHDRAW_HOVER);
            if withdraw.clicked() {
                pressed = Some(Effect::send(super::command(Command::Conversation(
                    ConversationCommand::WithdrawFollowUp(WithdrawFollowUp {
                        thread: thread.clone(),
                        run: run.clone(),
                        submission_id: receipt.submission_id.clone(),
                    }),
                ))));
            }
            let edit = Op {
                icon: icons::PENCIL_SIMPLE,
                name: "Edit",
                hover: EDIT_HOVER,
            };
            if edit_button(ui, edit, editable && free, editable) {
                pressed = start(Kind::Edit);
            }
        } else if !accepted && restorable {
            let hover = if receipt.state == InputReceiptState::Unknown {
                RESTORE_UNKNOWN_HOVER
            } else {
                RESTORE_HOVER
            };
            let restore = Op {
                icon: icons::ARROW_COUNTER_CLOCKWISE,
                name: "Restore",
                hover,
            };
            if edit_button(ui, restore, editable && free, editable) {
                pressed = start(Kind::Restore);
            }
        }
        pressed
    };
    actions_row(ui, icons, state, actions)
}

/// What an Edit or Restore icon is called and says.
struct Op<'a> {
    icon: &'a str,
    name: &'a str,
    hover: &'a str,
}

/// A button that says why it is off: the words were not kept, or the composer is in use.
fn edit_button(ui: &mut Ui, op: Op<'_>, enabled: bool, has_words: bool) -> bool {
    let off = if has_words {
        "Clear the composer first, or wait for the other edit"
    } else {
        "The text of this input was not kept"
    };
    action_icon(ui, op.icon, op.name, enabled)
        .on_hover_text(op.hover)
        .on_disabled_hover_text(off)
        .clicked()
}

/// Once per frame, after navigation and composer effects. Send a withdrawal made due by a
/// previous frame, then settle any result using the same current selection and composer.
pub(in crate::core_client) fn settle(
    tx: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut Shared,
    pane: &mut ConversationPane,
    selected: Option<&ThreadId>,
) -> Needs {
    // Nothing is sent or applied from a cut that is being replaced; the frame after the
    // install picks the operation up with the composer and selection as they are then.
    if shared.syncing() {
        return Needs::default();
    }
    send_withdrawal(tx, shared, selected);
    let (drafts, files, loading, epochs) = (
        &shared.drafts,
        &shared.attachment_drafts,
        &shared.loading_attachments,
        &shared.attachment_epochs,
    );
    let Some(execution) = shared.features.execution_mut() else {
        return Needs::default();
    };
    let Polled {
        poll,
        wants_pass,
        receipts,
    } = execution.queue_poll(selected, |thread| {
        guard_of(thread, drafts, files, loading, epochs)
    });
    match poll {
        Poll::Nothing => {}
        Poll::Apply { request, words } => {
            let draft = shared.drafts.entry(request.thread.to_string()).or_default();
            draft.text = words.text;
            draft.revision += 1;
            draft.reattach = Reattach::from_counts(words.image_count, words.attachment_count);
            crate::core_client::web_shell::drafts::edited(&request.thread, &draft.text);
            shared.status = match request.kind {
                Kind::Edit => "The follow-up was taken back and is in the composer.".into(),
                Kind::Restore => "The text is in the composer. It was not sent.".into(),
            };
            pane.request_composer_focus();
        }
        Poll::TakenBackButChanged { request } => {
            pane.notice(
                &request.thread,
                "A follow-up was taken back, but the composer had changed, so its text was not put there and is not kept."
                    .into(),
            );
            shared.status = "The follow-up was taken back; the composer had changed.".into();
        }
    }
    Needs {
        repaint: wants_pass,
        receipts,
    }
}

/// What the operation asks of the frame after [`settle`].
#[derive(Default)]
pub(in crate::core_client) struct Needs {
    /// The feature has a request to send in its next pass.
    pub repaint: bool,
    /// The thread whose receipts the connection is to read, once.
    pub receipts: Option<ThreadId>,
}
