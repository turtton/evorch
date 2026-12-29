//! The messages of a run's saved context: the filter by message role and the body of one message
//! read when the row is opened.
//!
//! The list the core sends is a summary per message (`get_run_context`). A row that is opened asks
//! the core for that one message (`get_context_message`) with the `snapshot_ref` of the list it
//! was chosen from, so a checkpoint saved since is answered as changed and never as another
//! message's text: the list is then read again by itself, and the message is asked for once more
//! under the new one. At most [`MAX_OPEN`] bodies are held; opening one more closes the oldest.
//! What is held belongs to one list: another run or a thread switch drops every body, a list read
//! again keeps open only the messages that are the same in it, and an answer to an ask made before
//! that is not applied.
use std::collections::BTreeMap;

use egui::{RichText, Sense, vec2};
use workbench_protocol::{
    errors::ErrorCode,
    ids::{OperationId, RunId},
    namespaces::diagnostics::{
        ContextMessage, ContextMessageBody, ContextMessageRole, GetContextMessage,
    },
    operation::{OperationState, OperationView},
};

use super::read::{Phase, Read, cut_note};
use crate::theme::{
    text::{h4, muted},
    tokens::{SP_1, SP_3, palette},
    widgets::{reason_label, soft_frame, spinner},
};

/// Bodies held at once.
pub(super) const MAX_OPEN: usize = 8;

/// The height a body takes before it scrolls inside its own frame.
const BODY_HEIGHT: f32 = 240.0;

/// The least height of the message list while a body is open: a body, the row above it and two
/// more rows, so that it can be read without scrolling the list.
pub(super) const OPEN_LIST_HEIGHT: f32 = BODY_HEIGHT + 3.0 * 32.0 + 4.0 * SP_3;

pub(super) const CHANGED: &str =
    "The run saved a newer checkpoint, so this is no longer the message that was listed.";
pub(super) const FOLLOWING: &str =
    "The run saved a newer checkpoint. The context is being read again…";
pub(super) const NO_TEXT: &str =
    "This message has no readable text: it holds only state replayed to the provider.";

/// Which messages of the list are shown, by who wrote them. The role of a message, not the
/// agent role of the Usage filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum RoleFilter {
    #[default]
    All,
    User,
    Assistant,
    ToolResult,
    System,
}

impl RoleFilter {
    pub(super) const ALL: [Self; 5] = [
        Self::All,
        Self::User,
        Self::Assistant,
        Self::ToolResult,
        Self::System,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::User => "User",
            Self::Assistant => "Assistant",
            Self::ToolResult => "Tool result",
            Self::System => "System",
        }
    }

    pub(super) fn matches(self, role: ContextMessageRole) -> bool {
        match self {
            Self::All => true,
            Self::User => role == ContextMessageRole::User,
            Self::Assistant => role == ContextMessageRole::Assistant,
            Self::ToolResult => role == ContextMessageRole::ToolResult,
            Self::System => role == ContextMessageRole::System,
        }
    }

    pub(super) fn keeps(self, message: &ContextMessage) -> bool {
        message.listed && self.matches(message.role)
    }
}

/// How a body read ended when it did not give a body.
enum Failure {
    /// The run saved another checkpoint: the list is out of date.
    Changed,
    /// The list is being read again because of that.
    Following,
    Text(String),
}

struct Slot {
    read: Read,
    request: Option<GetContextMessage>,
    /// The first ask, or a retry, is not sent yet.
    wanted: bool,
    body: Option<ContextMessageBody>,
    failure: Option<Failure>,
    /// The list was already read again for this message: one that changes once more waits for the
    /// person, so that a run that saves all the time is not chased.
    followed: bool,
}

/// An ask to send: the query and the generation its answer must carry.
pub(super) struct Ask {
    pub index: u32,
    pub generation: u64,
    pub request: GetContextMessage,
}

#[derive(Default)]
pub(super) struct Bodies {
    pub filter: RoleFilter,
    /// Changes whenever what is held is dropped, so an answer to an earlier ask is not applied.
    epoch: u64,
    /// The opened messages, oldest first.
    order: Vec<u32>,
    slots: BTreeMap<u32, Slot>,
    /// The latest generation of any message that was closed: a message opened again starts after
    /// it, so a late answer or refusal of its earlier opening is not taken for the new one.
    closed_generation: u64,
}

impl Bodies {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Drops every body: the list they belong to is gone.
    pub(super) fn reset(&mut self) {
        self.epoch += 1;
        self.order.clear();
        self.slots.clear();
    }

    pub(super) fn any_open(&self) -> bool {
        !self.slots.is_empty()
    }

    pub(super) fn is_open(&self, index: u32) -> bool {
        self.slots.contains_key(&index)
    }

    /// Opens a closed message and closes an open one. Opening one past [`MAX_OPEN`] closes the
    /// oldest open one.
    pub(super) fn toggle(&mut self, index: u32) {
        if self.close(index) {
            self.order.retain(|open| *open != index);
            return;
        }
        if self.order.len() >= MAX_OPEN {
            let oldest = self.order.remove(0);
            self.close(oldest);
        }
        self.order.push(index);
        self.slots.insert(
            index,
            Slot {
                read: Read::after(self.closed_generation),
                request: None,
                wanted: true,
                body: None,
                failure: None,
                followed: false,
            },
        );
    }

    /// Whether a message was answered as changed and the list is to be read again for it: true
    /// once per message.
    pub(super) fn take_changed(&mut self) -> bool {
        let mut found = false;
        for slot in self.slots.values_mut() {
            if matches!(slot.failure, Some(Failure::Changed)) && !slot.followed {
                slot.failure = Some(Failure::Following);
                found = true;
            }
        }
        found
    }

    /// The list `before` was replaced by `now`. A message that reads the same in both stays open
    /// and is asked for under the new list, its text left on screen until the answer; the others
    /// are closed. An answer to an ask of the old list is not applied any more.
    pub(super) fn follow(&mut self, before: &[ContextMessage], now: &[ContextMessage]) {
        let find = |list: &[ContextMessage], index: u32| {
            list.iter().find(|message| message.index == index).cloned()
        };
        self.epoch += 1;
        let gone: Vec<u32> = self
            .slots
            .keys()
            .copied()
            .filter(|index| {
                let held = find(now, *index);
                held.is_none() || held != find(before, *index)
            })
            .collect();
        for index in gone {
            self.close(index);
            self.order.retain(|open| *open != index);
        }
        for slot in self.slots.values_mut() {
            slot.followed |= matches!(slot.failure, Some(Failure::Following));
            slot.failure = None;
            slot.wanted = true;
        }
    }

    /// Drops the slot of `index`; false when it was not open.
    fn close(&mut self, index: u32) -> bool {
        let Some(slot) = self.slots.remove(&index) else {
            return false;
        };
        self.closed_generation = self.closed_generation.max(slot.read.generation());
        true
    }

    fn retry(&mut self, index: u32) {
        if let Some(slot) = self.slots.get_mut(&index) {
            slot.wanted = true;
            slot.failure = None;
            slot.body = None;
            slot.followed = false;
        }
    }

    /// The asks to send now for the list `snapshot_ref` names: a first ask of a message just
    /// opened or retried, and the same ask again once its operation settled.
    pub(super) fn due(&mut self, run: &RunId, snapshot_ref: &str) -> Vec<Ask> {
        let mut asks = Vec::new();
        for (index, slot) in &mut self.slots {
            if slot.wanted {
                slot.wanted = false;
                let operation_id: OperationId = slot.read.begin("diagnostics-context-message");
                slot.request = Some(GetContextMessage {
                    operation_id,
                    run: run.clone(),
                    snapshot_ref: snapshot_ref.to_owned(),
                    index: *index,
                });
            } else if !slot.read.take_ask_again() {
                continue;
            }
            if let Some(request) = slot.request.clone() {
                asks.push(Ask {
                    index: *index,
                    generation: slot.read.generation(),
                    request,
                });
            }
        }
        asks
    }

    /// The area's event for an operation: a settled one is asked for again.
    pub(super) fn event(&mut self, view: &OperationView) {
        for slot in self.slots.values_mut() {
            slot.read.event(view);
        }
    }

    /// An answer of the ask made at `generation` of message `index` in `epoch`. An answer of
    /// another epoch, of a message that was closed since or of an earlier ask is dropped.
    pub(super) fn answer(
        &mut self,
        epoch: u64,
        index: u32,
        generation: u64,
        operation: &OperationView,
        data: Option<ContextMessageBody>,
    ) {
        if epoch != self.epoch {
            return;
        }
        let Some(slot) = self.slots.get_mut(&index) else {
            return;
        };
        let current = slot.read.matches(generation, &operation.operation_id);
        let state = operation.state;
        let taken = slot.read.accept(generation, operation, data);
        if let Some(body) = taken {
            // The core answers the message that was asked for, or it is not shown.
            let asked = slot.request.as_ref();
            if asked.is_some_and(|asked| asked.snapshot_ref == body.snapshot_ref)
                && body.index == index
            {
                slot.body = Some(body);
                slot.failure = None;
                slot.followed = false;
            } else {
                slot.failure = Some(Failure::Text(
                    "The core answered another message than the one asked for.".into(),
                ));
            }
        } else if current && let OperationState::Failed { code } = state {
            slot.failure = Some(failure_of(code));
        }
    }

    /// The ask itself was refused or lost.
    pub(super) fn refused(&mut self, epoch: u64, index: u32, generation: u64, message: String) {
        if epoch != self.epoch {
            return;
        }
        if let Some(slot) = self.slots.get_mut(&index) {
            slot.read.fail(generation, message);
        }
    }
}

fn failure_of(code: ErrorCode) -> Failure {
    match code {
        ErrorCode::Conflict => Failure::Changed,
        ErrorCode::NotFound => {
            Failure::Text("The run's saved context is no longer available.".into())
        }
        ErrorCode::InvalidRequest => Failure::Text("This message cannot be shown.".into()),
        ErrorCode::StorageUnavailable => {
            Failure::Text("The run's saved context could not be read.".into())
        }
        other => Failure::Text(format!("The read failed ({other:?}).")),
    }
}

impl Bodies {
    /// The filter bar: a segment per role. True when the filter changed.
    pub(super) fn filter_bar(&mut self, ui: &mut egui::Ui) -> bool {
        let before = self.filter;
        ui.horizontal_wrapped(|ui| {
            ui.label(muted("Message role"));
            for filter in RoleFilter::ALL {
                if crate::panes::usage_widgets::segment(ui, self.filter == filter, filter.label()) {
                    self.filter = filter;
                }
            }
        });
        self.filter != before
    }

    /// The body under its row. A Retry pressed in it is asked for at the next drawing.
    pub(super) fn show(&mut self, ui: &mut egui::Ui, message: &ContextMessage, width: f32) {
        let mut retry = false;
        let Some(slot) = self.slots.get(&message.index) else {
            return;
        };
        soft_frame(palette().SURFACE_RAISED).show(ui, |ui| {
            ui.set_width((width - 2.0 * SP_3).max(1.0));
            match (&slot.failure, &slot.body, slot.read.phase()) {
                (Some(failure), _, _) => {
                    ui.horizontal_wrapped(|ui| {
                        let text = match failure {
                            Failure::Following => {
                                spinner(ui);
                                ui.label(muted(FOLLOWING));
                                return;
                            }
                            Failure::Changed => CHANGED,
                            Failure::Text(text) => text,
                        };
                        reason_label(ui, palette().ERROR_FG, text);
                        retry = ui.button("Retry").clicked();
                    });
                }
                (None, Some(body), phase) => {
                    // The message is the same in the list read again, so its text still holds; a
                    // read of it that failed is said all the same.
                    if let Phase::Failed(text) = phase {
                        ui.horizontal_wrapped(|ui| {
                            reason_label(ui, palette().ERROR_FG, text);
                            retry = ui.button("Retry").clicked();
                        });
                    }
                    body_text(ui, message, body);
                }
                (None, None, Phase::Failed(text)) => {
                    ui.horizontal_wrapped(|ui| {
                        reason_label(ui, palette().ERROR_FG, text);
                        retry = ui.button("Retry").clicked();
                    });
                }
                (None, None, _) => {
                    ui.horizontal(|ui| {
                        spinner(ui);
                        ui.label(muted("Reading the message…"));
                    });
                }
            }
        });
        if retry {
            self.retry(message.index);
        }
    }
}

fn body_text(ui: &mut egui::Ui, message: &ContextMessage, body: &ContextMessageBody) {
    ui.horizontal_wrapped(|ui| {
        ui.label(h4(format!("Message {}", message.index)));
        ui.label(muted(format!("{} bytes", body.text.total_bytes)));
    });
    if body.text.text.is_empty() {
        ui.label(muted(NO_TEXT));
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt(("core-context-body", message.index))
        .max_height(BODY_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(&body.text.text).monospace()).wrap());
        });
    if body.text.truncated {
        ui.label(muted(cut_note(body.text.text.len(), body.text.total_bytes)));
    }
}

/// One row of the list: the caret that says whether the body is open, the role, the size and the
/// first line. True when it was clicked to open or close the body.
pub(super) fn message_row(ui: &mut egui::Ui, label: &str, open: bool) -> bool {
    let mut clicked = false;
    crate::theme::widgets::compact_row(ui, open, |ui| {
        let (slot, caret_response) =
            ui.allocate_exact_size(vec2(16.0, crate::theme::tokens::ROW_DENSE), Sense::click());
        let caret = if open {
            crate::theme::icons::CARET_DOWN
        } else {
            crate::theme::icons::CARET_RIGHT
        };
        ui.painter().text(
            slot.center(),
            egui::Align2::CENTER_CENTER,
            caret,
            egui::FontId::proportional(crate::theme::tokens::FONT_SMALL),
            palette().TEXT_MUTED,
        );
        ui.add_space(SP_1);
        let response = crate::theme::widgets::fill_label(
            ui,
            label,
            crate::theme::tokens::ROW_DENSE,
            Sense::click(),
        );
        response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, open, label));
        clicked = response.clicked() || caret_response.clicked();
    });
    clicked
}
