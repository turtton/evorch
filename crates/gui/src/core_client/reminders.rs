//! The selected thread's scheduled reminders. Only the core decides when they fire.
mod cancel;
mod form;

use super::{
    features::{FeatureContext, FeatureReply},
    run_tabs::RunPane,
    shell::Effect,
};
use crate::theme::{
    icons,
    widgets::{accessible, hidden_text, pending_button, status_lines_in_view},
};
use chrono::{DateTime, Local};
use egui::Ui;
use std::collections::BTreeMap;
use workbench_protocol::{
    commands::Command,
    conversation::{
        self, ConversationCommand, ConversationQuery, ConversationReply, ConversationResult,
        ReminderSchedulePreview, ReminderTiming,
    },
    ids::{PageCursor, ProjectId, ThreadId},
    queries::{PageRequest, Query, QueryReply},
    views::{CommittedMessage, MessageContent},
    wire::UnixMillis,
};

const EXPLANATION: &str =
    "Fires while evorch is running; late reminders are delivered on next start.";
type Target = (ProjectId, ThreadId);

#[derive(Default)]
pub(super) struct Model {
    target: Option<Target>,
    pub(super) active: Option<conversation::ReminderPage>,
    history: Option<conversation::ReminderPage>,
    want_history: bool,
    dirty: bool,
    /// The current request, not a response from a previous selection or connection.
    pending: Option<(u64, conversation::ReminderListStatus, bool)>,
    mutation: Option<(u64, Option<String>)>,
    completed: Option<String>,
    next_history: Option<PageCursor>,
    hover: Option<Target>,
    hover_pending: Option<(u64, Target)>,
    hover_previews: BTreeMap<Target, Option<String>>,
    outbox: Option<(ConversationCommand, Option<String>)>,
    /// The registration that follows a cancel of the original, once the core confirms it.
    chain: Option<conversation::ScheduleReminder>,
    /// A registration to register again, read from the core, and the form it opens.
    prefill: Option<Prefill>,
    template_request: Option<TemplateRequest>,
    template_pending: Option<(u64, TemplateRequest)>,
    /// Changes when the popup is to be opened for a re-registration.
    open_token: Option<String>,
    /// The rule the form last asked about, not yet sent; the newest wins.
    preview_request: Option<form::PreviewInput>,
    preview_pending: Option<(u64, form::PreviewInput)>,
    /// A registration over an original, waiting for the core to read the rule again: the
    /// preview on screen may be older than the time the rule needs to be in the future.
    verifying: Option<(conversation::CancelReminder, conversation::ScheduleReminder)>,
    verify_pending: Option<(
        u64,
        conversation::CancelReminder,
        conversation::ScheduleReminder,
        form::PreviewInput,
    )>,
    /// What the core said of an input. A form shows it only for the input it asked about.
    preview: Option<(
        form::PreviewInput,
        Result<conversation::ReminderSchedulePreview, String>,
    )>,
    error: Option<String>,
    /// Kept through `reset`: a sent Cancel is answered whatever is selected then.
    cancels: cancel::Cancels,
}

/// What the form starts from when a registration is registered again.
#[derive(Clone)]
struct Prefill {
    /// Names this reading, so that a form fills itself from it once.
    token: String,
    template: conversation::ReminderTemplate,
    /// The core confirmed the cancel of the original; only the new registration is left.
    original_cancelled: bool,
}

#[derive(Debug, Clone)]
struct TemplateRequest {
    id: workbench_protocol::ids::ReminderId,
    /// Re-read whether the original is still active; the form's draft stays as it is.
    refresh: bool,
}

#[derive(Debug)]
pub enum Intent {
    Schedule(conversation::ScheduleReminder),
    /// Cancel the reminder shown in the row with this id.
    Cancel(
        conversation::CancelReminder,
        workbench_protocol::ids::ReminderId,
    ),
    /// Read again whether a cancelled reminder is still scheduled.
    RetryCancel(Target),
    /// Cancel the original and, once the core confirms it, register the new one.
    Replace(conversation::CancelReminder, conversation::ScheduleReminder),
    /// Open the form with the text and repeat of a registration; nothing is changed by it.
    Reregister {
        thread: ThreadId,
        id: workbench_protocol::ids::ReminderId,
    },
    /// Leave the re-registration; the draft is dropped by the form.
    DiscardReregister(Target),
    History(Target, bool),
    NextHistory(Target, PageCursor),
    /// Ask the core what a repeat would register.
    Preview(Target, form::PreviewInput),
}

impl Model {
    pub(super) fn preview(&self, project: &ProjectId, thread: &ThreadId) -> Option<&str> {
        let target = (project.clone(), thread.clone());
        if self.target.as_ref() == Some(&target) {
            return self
                .active
                .as_ref()?
                .reminders
                .items
                .first()
                .map(|r| r.body.as_str());
        }
        self.hover_previews.get(&target).and_then(Option::as_deref)
    }

    pub(super) fn hover(&mut self, target: Target) {
        if self.target.as_ref() != Some(&target)
            && !self.hover_previews.contains_key(&target)
            && self
                .hover_pending
                .as_ref()
                .is_none_or(|(_, pending)| pending != &target)
        {
            self.hover = Some(target);
        }
    }

    pub(super) fn reminder_changed(&mut self, thread: &ThreadId) {
        self.hover_previews.retain(|(_, t), _| thread != t);
        if self
            .hover_pending
            .as_ref()
            .is_some_and(|(_, (_, t))| thread == t)
        {
            self.hover_pending = None;
        }
        self.changed(Some(thread));
    }

    pub(super) fn reset(&mut self) {
        let mut cancels = std::mem::take(&mut self.cancels);
        cancels.restart();
        *self = Self {
            cancels,
            ..Self::default()
        };
    }

    pub(super) fn changed(&mut self, changed: Option<&ThreadId>) {
        if self
            .target
            .as_ref()
            .is_some_and(|(_, t)| changed.is_none_or(|id| id == t))
        {
            self.dirty = true;
        }
    }

    pub(super) fn enqueue(&mut self, intent: Intent) {
        let target = match &intent {
            Intent::Schedule(r) => (&r.project, &r.thread),
            Intent::Cancel(r, _) | Intent::Replace(r, _) => (&r.project, &r.thread),
            Intent::History((p, t), _)
            | Intent::NextHistory((p, t), _)
            | Intent::Preview((p, t), _)
            | Intent::DiscardReregister((p, t))
            | Intent::RetryCancel((p, t)) => (p, t),
            // The card knows its thread; the project is the one shown.
            Intent::Reregister { thread, .. } => match &self.target {
                Some((project, _)) => (project, thread),
                None => return,
            },
        };
        if self.target.as_ref().map(|(p, t)| (p, t)) != Some(target) {
            return;
        }
        let busy = self.busy();
        match intent {
            Intent::History(_, visible) => {
                self.want_history = visible;
                if visible && self.history.is_none() {
                    self.error = None;
                    self.dirty = true;
                }
            }
            Intent::NextHistory(_, cursor) => self.next_history = Some(cursor),
            Intent::Schedule(r) if !busy => {
                let operation = r.client_operation_id.clone();
                self.cancels
                    .clear_note(&(r.project.clone(), r.thread.clone()));
                self.outbox = Some((ConversationCommand::ScheduleReminder(r), Some(operation)));
            }
            Intent::Cancel(r, row) if !busy => {
                let body = self
                    .active
                    .iter()
                    .flat_map(|page| &page.reminders.items)
                    .find(|item| item.id == row)
                    .map_or("", |item| item.body.as_str());
                self.cancels
                    .press((r.project.clone(), r.thread.clone()), row, r.id, body);
                self.error = None;
            }
            Intent::RetryCancel(target) => {
                self.cancels.retry(&target);
                self.error = None;
                self.dirty = true;
            }
            Intent::Replace(cancel, schedule) if !busy => {
                self.cancels
                    .clear_note(&(cancel.project.clone(), cancel.thread.clone()));
                if matches!(schedule.timing, ReminderTiming::Repeat { .. }) {
                    // Nothing is cancelled until the core has read the rule again.
                    self.verifying = Some((cancel, schedule));
                } else {
                    self.chain = Some(schedule);
                    self.outbox = Some((ConversationCommand::CancelReminder(cancel), None));
                }
            }
            Intent::Reregister { id, .. } if !busy && self.template_pending.is_none() => {
                if self.active.as_ref().is_some_and(|a| a.summary.can_schedule) {
                    self.template_request = Some(TemplateRequest { id, refresh: false });
                } else {
                    self.error = Some("Reminders cannot be scheduled in this conversation".into());
                    self.open_token = Some(uuid::Uuid::new_v4().to_string());
                }
            }
            Intent::DiscardReregister(_) => {
                self.prefill = None;
                self.error = None;
            }
            Intent::Preview(_, input) => {
                let known = self.preview_for(&input).is_some()
                    || self.preview_request.as_ref() == Some(&input)
                    || self
                        .preview_pending
                        .as_ref()
                        .is_some_and(|(_, p)| p == &input);
                if !known {
                    self.preview_request = Some(input);
                }
            }
            _ => {}
        }
    }

    fn busy(&self) -> bool {
        self.mutation.is_some()
            || self.outbox.is_some()
            || self.chain.is_some()
            || self.verifying.is_some()
            || self.verify_pending.is_some()
            || self
                .target
                .as_ref()
                .is_some_and(|target| self.cancels.is_open(target))
    }

    /// What the core said of this input, if it has said it.
    fn preview_for(
        &self,
        input: &form::PreviewInput,
    ) -> Option<&Result<conversation::ReminderSchedulePreview, String>> {
        self.preview
            .as_ref()
            .filter(|(read, _)| read == input)
            .map(|(_, reading)| reading)
    }

    pub(super) fn maintain(&mut self, ctx: &mut FeatureContext<'_>, tag: &mut u64) {
        let target = ctx
            .connected()
            .then(|| {
                ctx.selection()
                    .project
                    .clone()
                    .zip(ctx.selection().thread.clone())
            })
            .flatten();
        if self.target != target {
            let previews = std::mem::take(&mut self.hover_previews);
            let hover = self.hover.take();
            let pending = self.hover_pending.take();
            self.reset();
            self.hover_previews = previews;
            self.hover = hover;
            self.hover_pending = pending;
            self.target = target;
            self.dirty = self.target.is_some();
        }
        if ctx.connected()
            && self.hover_pending.is_none()
            && let Some((project, thread)) = self.hover.take()
        {
            *tag += 1;
            self.hover_pending = Some((*tag, (project.clone(), thread.clone())));
            ctx.query(
                *tag,
                Query::Conversation(ConversationQuery::ListReminders(
                    conversation::ListReminders {
                        project,
                        thread,
                        status: conversation::ReminderListStatus::Active,
                        page: PageRequest {
                            cursor: None,
                            limit: 1,
                        },
                    },
                )),
            );
        }
        let Some((project, thread)) = self.target.clone() else {
            return;
        };
        if !ctx.cache().threads.contains_key(thread.as_str()) {
            return;
        }
        if let Some((cmd, operation)) = self.outbox.take() {
            *tag += 1;
            self.mutation = Some((*tag, operation));
            self.error = None;
            ctx.command(*tag, Command::Conversation(cmd));
        }
        let shown = (project.clone(), thread.clone());
        if let Some(id) = self.cancels.send(&shown, tag) {
            ctx.command(
                *tag,
                Command::Conversation(ConversationCommand::CancelReminder(
                    conversation::CancelReminder {
                        project: project.clone(),
                        thread: thread.clone(),
                        id,
                    },
                )),
            );
        }
        if !ctx.reads_held()
            && let Some(id) = self.cancels.template_read(&shown, tag)
        {
            ctx.query(
                *tag,
                Query::Conversation(ConversationQuery::GetReminderTemplate(
                    conversation::GetReminderTemplate {
                        project: project.clone(),
                        thread: thread.clone(),
                        id,
                    },
                )),
            );
        }
        if self.template_pending.is_none()
            && let Some(request) = self.template_request.take()
        {
            *tag += 1;
            self.template_pending = Some((*tag, request.clone()));
            ctx.query(
                *tag,
                Query::Conversation(ConversationQuery::GetReminderTemplate(
                    conversation::GetReminderTemplate {
                        project: project.clone(),
                        thread: thread.clone(),
                        id: request.id,
                    },
                )),
            );
        }
        if self.preview_pending.is_none()
            && let Some(input) = self.preview_request.take()
        {
            *tag += 1;
            self.preview_pending = Some((*tag, input.clone()));
            ctx.query(
                *tag,
                Query::Conversation(ConversationQuery::PreviewReminderSchedule(
                    conversation::PreviewReminderSchedule {
                        project: project.clone(),
                        thread: thread.clone(),
                        rule: input.rule,
                        timezone: input.timezone,
                        end: input.end,
                    },
                )),
            );
        }
        if let Some(input) = self.take_verification(tag) {
            ctx.query(
                *tag,
                Query::Conversation(ConversationQuery::PreviewReminderSchedule(
                    conversation::PreviewReminderSchedule {
                        project: project.clone(),
                        thread: thread.clone(),
                        rule: input.rule,
                        timezone: input.timezone,
                        end: input.end,
                    },
                )),
            );
        }
        if self.pending.is_some() || ctx.reads_held() {
            return;
        }
        let (status, cursor) = if self.dirty {
            self.dirty = false;
            self.history = None;
            self.next_history = None;
            (conversation::ReminderListStatus::Active, None)
        } else if let Some(cursor) = self.next_history.take() {
            (conversation::ReminderListStatus::History, Some(cursor))
        } else if self.want_history && self.history.is_none() {
            // A failed history request stays failed until Retry or another invalidation.
            if self.error.is_some() {
                return;
            }
            (conversation::ReminderListStatus::History, None)
        } else {
            return;
        };
        *tag += 1;
        self.pending = Some((*tag, status, cursor.is_some()));
        if status == conversation::ReminderListStatus::Active {
            self.cancels.list_read(&shown, *tag);
        }
        ctx.query(
            *tag,
            Query::Conversation(ConversationQuery::ListReminders(
                conversation::ListReminders {
                    project,
                    thread,
                    status,
                    page: PageRequest { cursor, limit: 16 },
                },
            )),
        );
    }

    /// What the core is to read again before an original is cancelled for a new repeat.
    fn take_verification(&mut self, tag: &mut u64) -> Option<form::PreviewInput> {
        if self.verify_pending.is_some() {
            return None;
        }
        let (cancel, schedule) = self.verifying.take()?;
        let ReminderTiming::Repeat {
            rule,
            timezone,
            end,
        } = schedule.timing.clone()
        else {
            return None;
        };
        let input = form::PreviewInput {
            rule,
            timezone,
            end,
        };
        *tag += 1;
        self.verify_pending = Some((*tag, cancel, schedule, input.clone()));
        Some(input)
    }

    pub(super) fn owns(&self, tag: u64) -> bool {
        self.pending.as_ref().is_some_and(|p| p.0 == tag)
            || self.mutation.as_ref().is_some_and(|p| p.0 == tag)
            || self.hover_pending.as_ref().is_some_and(|p| p.0 == tag)
            || self.template_pending.as_ref().is_some_and(|p| p.0 == tag)
            || self.preview_pending.as_ref().is_some_and(|p| p.0 == tag)
            || self.verify_pending.as_ref().is_some_and(|p| p.0 == tag)
            || self.cancels.owns(tag)
    }

    pub(super) fn reply(&mut self, tag: u64, reply: FeatureReply) {
        if self.cancels.owns(tag) {
            let reread = self.cancels.reply(tag, reply);
            if reread.is_some() && reread == self.target {
                self.dirty = true;
            }
        } else if self.hover_pending.as_ref().is_some_and(|p| p.0 == tag) {
            let (_, target) = self.hover_pending.take().unwrap();
            let body = match reply {
                FeatureReply::Query(Ok(QueryReply::Conversation(
                    ConversationReply::Reminders(page),
                ))) => page.reminders.items.into_iter().next().map(|r| r.body),
                _ => None,
            };
            self.hover_previews.insert(target, body);
        } else if self.pending.as_ref().is_some_and(|p| p.0 == tag) {
            let (_, status, more) = self.pending.take().unwrap();
            if status == conversation::ReminderListStatus::Active
                && let Some(target) = &self.target
            {
                let page = match &reply {
                    FeatureReply::Query(Ok(QueryReply::Conversation(
                        ConversationReply::Reminders(page),
                    ))) => Some(page),
                    _ => None,
                };
                self.cancels.list_answered(target, tag, page);
            }
            match reply {
                FeatureReply::Query(Ok(QueryReply::Conversation(
                    ConversationReply::Reminders(page),
                ))) => match status {
                    conversation::ReminderListStatus::Active => self.active = Some(page),
                    conversation::ReminderListStatus::History if more => {
                        if let Some(history) = &mut self.history {
                            history.reminders.items.extend(page.reminders.items);
                            history.reminders.next_cursor = page.reminders.next_cursor;
                        }
                    }
                    conversation::ReminderListStatus::History => self.history = Some(page),
                },
                FeatureReply::Query(Err(error)) => self.error = Some(error.message),
                _ => self.error = Some("Could not read reminders".into()),
            }
        } else if self.template_pending.as_ref().is_some_and(|p| p.0 == tag) {
            let (_, request) = self.template_pending.take().unwrap();
            match reply {
                FeatureReply::Query(Ok(QueryReply::Conversation(
                    ConversationReply::ReminderTemplate(template),
                ))) if request.refresh => {
                    if let Some(prefill) = self
                        .prefill
                        .as_mut()
                        .filter(|p| p.template.id == template.id)
                    {
                        prefill.template.active = template.active;
                    }
                }
                FeatureReply::Query(Ok(QueryReply::Conversation(
                    ConversationReply::ReminderTemplate(template),
                ))) => {
                    self.prefill = Some(Prefill {
                        token: uuid::Uuid::new_v4().to_string(),
                        template,
                        original_cancelled: false,
                    });
                    self.open_token = Some(uuid::Uuid::new_v4().to_string());
                    self.error = None;
                }
                FeatureReply::Query(Err(error)) if !request.refresh => {
                    self.error = Some(error.message);
                    self.open_token = Some(uuid::Uuid::new_v4().to_string());
                }
                _ if request.refresh => {}
                _ => {
                    self.error = Some("Could not read the reminder to register again".into());
                    self.open_token = Some(uuid::Uuid::new_v4().to_string());
                }
            }
        } else if self.verify_pending.as_ref().is_some_and(|p| p.0 == tag) {
            let (_, cancel, schedule, input) = self.verify_pending.take().unwrap();
            let reading = read_preview(reply);
            match &reading {
                Ok(ReminderSchedulePreview::Valid { .. }) => {
                    self.chain = Some(schedule);
                    self.outbox = Some((ConversationCommand::CancelReminder(cancel), None));
                }
                Ok(ReminderSchedulePreview::Invalid { message, .. }) | Err(message) => {
                    self.error = Some(format!("Nothing was cancelled: {message}"));
                }
            }
            self.preview = Some((input, reading));
        } else if self.preview_pending.as_ref().is_some_and(|p| p.0 == tag) {
            let (_, input) = self.preview_pending.take().unwrap();
            self.preview = Some((input, read_preview(reply)));
        } else if self.mutation.as_ref().is_some_and(|p| p.0 == tag) {
            let (_, operation) = self.mutation.take().unwrap();
            let confirmed = matches!(
                &reply,
                FeatureReply::Command(Ok(reply))
                    if matches!(
                        reply.result.as_deref(),
                        Some(workbench_protocol::commands::CommandResult::Conversation(
                            ConversationResult::ReminderScheduled { .. }
                                | ConversationResult::ReminderCancelled { .. }
                        ))
                    )
            );
            let failure = match reply {
                FeatureReply::Command(Err(error)) => error.message,
                _ => "The core did not confirm the reminder change".into(),
            };
            if !confirmed {
                // An answer that never came may still have changed something: read the list.
                self.dirty = true;
            }
            if operation.is_none()
                && let Some(schedule) = self.chain.take()
            {
                if confirmed {
                    if let Some(prefill) = &mut self.prefill {
                        prefill.original_cancelled = true;
                    }
                    self.dirty = true;
                    self.error = None;
                    let operation = schedule.client_operation_id.clone();
                    self.outbox = Some((
                        ConversationCommand::ScheduleReminder(schedule),
                        Some(operation),
                    ));
                } else {
                    // The original may have ended in the meantime; read whether it is
                    // still active, and keep the draft.
                    self.error = Some(failure);
                    if let Some(prefill) = &self.prefill {
                        self.template_request = Some(TemplateRequest {
                            id: prefill.template.id.clone(),
                            refresh: true,
                        });
                    }
                }
            } else if confirmed {
                if operation.is_some() {
                    self.prefill = None;
                }
                self.completed = operation;
                self.dirty = true;
                self.error = None;
            } else if operation.is_some()
                && self.prefill.as_ref().is_some_and(|p| p.original_cancelled)
            {
                self.error = Some(format!(
                    "The original is cancelled, but the new reminder was not registered: {failure}. Your draft is kept."
                ));
            } else {
                self.error = Some(failure);
            }
        }
    }
}

fn read_preview(reply: FeatureReply) -> Result<conversation::ReminderSchedulePreview, String> {
    match reply {
        FeatureReply::Query(Ok(QueryReply::Conversation(
            ConversationReply::ReminderSchedulePreview(preview),
        ))) => Ok(preview),
        FeatureReply::Query(Err(error)) => Err(error.message),
        _ => Err("Could not read the rule".into()),
    }
}

fn format_instant(at: UnixMillis, zone: Option<&str>, fmt: &str) -> String {
    let Some(utc) = i64::try_from(at.get())
        .ok()
        .and_then(DateTime::from_timestamp_millis)
    else {
        return "Unknown time".into();
    };
    match zone.and_then(|name| name.parse::<chrono_tz::Tz>().ok()) {
        Some(zone) => utc.with_timezone(&zone).format(fmt).to_string(),
        None => utc.with_timezone(&Local).format(fmt).to_string(),
    }
}

fn local(ms: UnixMillis) -> Option<DateTime<Local>> {
    DateTime::from_timestamp_millis(i64::try_from(ms.get()).ok()?)
        .map(|dt| dt.with_timezone(&Local))
}
fn display(ms: UnixMillis, fmt: &str) -> String {
    local(ms).map_or_else(
        || "Unknown time".into(),
        |value| value.format(fmt).to_string(),
    )
}

fn hold(held: conversation::ReminderHold) -> &'static str {
    match held {
        conversation::ReminderHold::Archived => "Held: archived",
        conversation::ReminderHold::Stopped => "Held: stopped",
    }
}

pub(super) fn badges(
    ui: &mut Ui,
    summary: conversation::ThreadReminderSummary,
    body: Option<&str>,
) -> bool {
    let mut hovered = false;
    if let Some(at) = summary.next_due_at {
        let lead = ui.label(display(at, "%H:%M"));
        hovered = lead.hovered();
        if let Some(body) = body {
            lead.on_hover_text(body);
        }
    }
    if let Some(reason) = summary.held {
        ui.label(hold(reason));
    }
    if summary.failed_count > 0 {
        ui.label(format!("Failed: {}", summary.failed_count));
    }
    hovered
}

/// The icon in the composer's selector row that opens the reminders popup. Its accessible
/// name is "Reminders"; the tooltip adds what is next.
pub(super) fn trigger(
    ui: &mut Ui,
    model: &Model,
    project: &ProjectId,
    thread: &ThreadId,
    effects: &mut Vec<Effect>,
) {
    if model.target.as_ref() != Some(&(project.clone(), thread.clone())) {
        return;
    }
    let Some(active) = &model.active else { return };
    let summary = active.summary;
    if !summary.can_schedule && summary.active_count == 0 && !summary.has_history {
        return;
    }
    let status = summary.next_due_at.map_or_else(
        || "No upcoming reminders".into(),
        |time| {
            format!(
                "Next {} · {} reminders",
                display(time, "%H:%M"),
                summary.active_count
            )
        },
    );
    let response = ui.button(icons::BELL);
    accessible(&response, "Reminders");
    let response = response.on_hover_text(format!("Reminders\n{status}"));
    // Registering again opens the popup once per reading, whatever was clicked.
    if let Some(token) = &model.open_token {
        let seen = ui.scope_id().with("reminders-opened");
        if ui.data(|d| d.get_temp::<String>(seen)).as_ref() != Some(token) {
            egui::Popup::open_id(ui.ctx(), egui::Popup::default_response_id(&response));
            ui.data_mut(|d| d.insert_temp(seen, token.clone()));
        }
    }
    // A popup taller than the room around the button would be clipped, and what is clipped
    // cannot be reached: the list and the form scroll inside the room there is.
    let screen = ui.ctx().content_rect();
    let room = (response.rect.top() - screen.top()).max(screen.bottom() - response.rect.bottom());
    let budget = (room - 190.0).clamp(160.0, 900.0);
    egui::Popup::menu(&response)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(460.0);
            ui.heading("Reminders");
            ui.label(EXPLANATION);
            if let Some(error) = &model.error {
                ui.colored_label(ui.visuals().warn_fg_color, error);
            }
            let shown = (project.clone(), thread.clone());
            if let Some(note) = model.cancels.note(&shown) {
                ui.colored_label(ui.visuals().warn_fg_color, note);
            }
            if model.cancels.read_failed(&shown) && ui.button("Retry checking the cancel").clicked()
            {
                effects.push(Effect::Reminder(Intent::RetryCancel(shown)));
            }
            ui.horizontal(|ui| {
                for (history, label) in [(false, "Upcoming"), (true, "History")] {
                    if ui
                        .selectable_label(model.want_history == history, label)
                        .clicked()
                    {
                        effects.push(Effect::Reminder(Intent::History(
                            (project.clone(), thread.clone()),
                            history,
                        )));
                    }
                }
            });
            if model.error.is_some()
                && model.want_history
                && model.history.is_none()
                && ui.button("Retry reading history").clicked()
            {
                effects.push(Effect::Reminder(Intent::History(
                    (project.clone(), thread.clone()),
                    true,
                )));
            }
            let page = if model.want_history {
                model.history.as_ref()
            } else {
                Some(active)
            };
            egui::ScrollArea::vertical()
                .id_salt("reminders-popup")
                .max_height(budget)
                // An area's content may not grow past the size it had; the scroll area asks for
                // its room and shrinks to its content from there.
                .min_scrolled_height(budget)
                .show(ui, |ui| {
                    let list_room = (budget * 0.45).min(280.0);
                    egui::ScrollArea::vertical()
                        .id_salt("reminders-list")
                        .max_height(list_room)
                        .min_scrolled_height(list_room)
                        .show(ui, |ui| {
                            let Some(page) = page else {
                                ui.label("Reading reminder history…");
                                return;
                            };
                            if page.reminders.items.is_empty() {
                                ui.label("No reminders");
                            }
                            for r in &page.reminders.items {
                                // The buttons are named after their reminder, not their place
                                // in the list: a press on one is never a click of another's.
                                let id = egui::Id::unique((
                                    "reminder-row",
                                    project,
                                    thread,
                                    &r.management_id,
                                    &r.id,
                                ));
                                ui.scope_builder(egui::UiBuilder::new().scope_id(id), |ui| {
                                    row(
                                        ui,
                                        model,
                                        r,
                                        summary.can_schedule,
                                        (project, thread),
                                        effects,
                                    );
                                });
                                ui.separator();
                            }
                            if model.want_history
                                && let Some(cursor) = &page.reminders.next_cursor
                                && ui
                                    .add_enabled(
                                        model.pending.is_none(),
                                        egui::Button::new("Read earlier reminders"),
                                    )
                                    .clicked()
                            {
                                effects.push(Effect::Reminder(Intent::NextHistory(
                                    (project.clone(), thread.clone()),
                                    cursor.clone(),
                                )));
                            }
                        });
                    if !summary.can_schedule {
                        return;
                    }
                    let target = (project.clone(), thread.clone());
                    form::show(
                        ui,
                        &form::Form {
                            model,
                            target: &target,
                            active_count: summary.active_count,
                            default_zone: &active.default_zone,
                        },
                        effects,
                    );
                });
        });
}

/// One reminder of the list: when, what, who, how it repeats, and what can be done with it.
/// A row whose saved data cannot be read offers nothing that would act on it.
fn row(
    ui: &mut Ui,
    model: &Model,
    r: &conversation::ReminderView,
    can_schedule: bool,
    (project, thread): (&ProjectId, &ThreadId),
    effects: &mut Vec<Effect>,
) {
    let unreadable = matches!(r.repeat, Some(conversation::ReminderRepeatView::Invalid));
    ui.horizontal_wrapped(|ui| {
        ui.label(display(r.due_at, "%b %d %H:%M"));
        ui.label(&r.body);
        match (r.held, r.failure, r.state) {
            (Some(reason), _, _) => {
                ui.label(hold(reason));
            }
            (_, Some(conversation::ReminderFailure::ProjectChanged), _) => {
                ui.label("Failed: project changed");
            }
            (_, Some(conversation::ReminderFailure::IneligibleRootRole), _) => {
                ui.label("Failed: root is not an Orchestrator");
            }
            (_, Some(conversation::ReminderFailure::InvalidRecurrence), _) => {
                ui.label("Failed: invalid recurrence");
            }
            (_, _, conversation::ReminderState::Cancelled) => {
                ui.label("Cancelled");
            }
            (_, _, conversation::ReminderState::Delivered) => {
                let covered = r
                    .delivery
                    .as_ref()
                    .and_then(|d| d.occurrences)
                    .filter(|o| o.covered_count > 1);
                ui.label(covered.map_or_else(
                    || "Delivered".to_owned(),
                    |o| format!("Delivered · covered {} times", o.covered_count),
                ));
            }
            _ => {}
        }
    });
    let mut unconfirmed = false;
    ui.horizontal_wrapped(|ui| {
        let who = match &r.creator {
            conversation::ReminderCreator::Human => "by you".to_owned(),
            conversation::ReminderCreator::Agent { role, .. } => format!("by {role}"),
        };
        let line = match &r.repeat {
            Some(conversation::ReminderRepeatView::Valid {
                rule,
                timezone,
                zone_origin,
                end,
                occurrence,
            }) => {
                let zone = timezone.as_deref().map_or_else(String::new, |zone| {
                    let note = match zone_origin {
                        Some(conversation::ReminderZoneOrigin::UtcFallback) => {
                            " (host zone unknown)"
                        }
                        _ => "",
                    };
                    format!(" · {zone}{note}")
                });
                let progress = match end {
                    conversation::ReminderEnd::Count { count } => {
                        format!("{occurrence} of {count}")
                    }
                    conversation::ReminderEnd::Until { until } => format!(
                        "#{occurrence}, until {}",
                        format_instant(*until, timezone.as_deref(), "%b %d %H:%M")
                    ),
                };
                format!("↻ {rule}{zone} · {progress} · {who}")
            }
            Some(conversation::ReminderRepeatView::Invalid) => "↻ Invalid reminder data".to_owned(),
            None => format!("once · {who}"),
        };
        ui.label(egui::RichText::new(line).small().weak());
        if unreadable {
            return;
        }
        let enabled = !model.busy() && model.template_pending.is_none();
        let reusable = can_schedule
            && !matches!(
                r.failure,
                Some(
                    conversation::ReminderFailure::ProjectChanged
                        | conversation::ReminderFailure::InvalidRecurrence
                )
            );
        if !reusable {
            // Cancel keeps its own id when Re-register goes away while it is pressed.
            ui.skip_ahead_auto_ids(1);
        } else if ui
            .add_enabled(enabled, egui::Button::new("Re-register…"))
            .on_hover_text("Open the form with this text and repeat")
            .clicked()
        {
            effects.push(Effect::Reminder(Intent::Reregister {
                thread: thread.clone(),
                id: r.management_id.clone(),
            }));
        }
        if !r.state.is_undelivered() {
            return;
        }
        if let Some(lost) = model
            .cancels
            .waiting(&(project.clone(), thread.clone()), &r.id)
        {
            let button = egui::Button::new(hidden_text("Cancel"));
            pending_button(ui, button, "Cancelling…");
            unconfirmed = lost;
        } else if ui
            .add_enabled(!model.busy(), egui::Button::new("Cancel"))
            .clicked()
        {
            effects.push(Effect::Reminder(Intent::Cancel(
                conversation::CancelReminder {
                    project: project.clone(),
                    thread: thread.clone(),
                    id: r.management_id.clone(),
                },
                r.id.clone(),
            )));
            // This frame is drawn again, so that it shows the row as cancelling.
            ui.ctx().request_discard("show the reminder as cancelling");
        }
    });
    let lost = unconfirmed.then_some("Cancel unconfirmed… Reading the latest state.");
    let place = ui.scope_id().with("reminder-lines");
    status_lines_in_view(ui, place, lost.as_slice());
}

pub(super) fn card(ui: &mut Ui, message: &CommittedMessage, effects: &mut Vec<Effect>) {
    let Some(r) = &message.reminder else {
        return;
    };
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.strong("Reminder fired");
        if let MessageContent::Inline { text } = &message.content {
            ui.label(text);
        }
        ui.label(format!(
            "Scheduled {} → delivered {}",
            display(r.due_at, "%b %d %H:%M"),
            display(r.delivered_at, "%b %d %H:%M")
        ));
        if let Some(o) = r.occurrences.filter(|o| o.covered_count > 1) {
            ui.label(format!(
                "Covers {} scheduled times, through {}",
                o.covered_count,
                display(o.last_due_at, "%b %d %H:%M")
            ));
        }
        let reason = match r.delay_reason {
            Some(conversation::ReminderDelayReason::StartupOverdue) => "Overdue at core startup",
            Some(conversation::ReminderDelayReason::Archived) => "Held while archived",
            Some(conversation::ReminderDelayReason::Stopped) => "Held while stopped",
            Some(conversation::ReminderDelayReason::TurnBoundary) => "Waited for a turn boundary",
            Some(conversation::ReminderDelayReason::Retry) => "Delivery retried",
            Some(conversation::ReminderDelayReason::LateDelivery) => "Late delivery",
            None => "On time",
        };
        ui.label(if r.late_ms > 0 {
            format!("{:.1} s late · {reason}", r.late_ms as f64 / 1_000.0)
        } else {
            reason.to_owned()
        });
        ui.label(match &r.creator {
            conversation::ReminderCreator::Human => "Created by you".to_owned(),
            conversation::ReminderCreator::Agent { role, .. } => format!("Created by {role}"),
        });
        let link = match r.wake {
            conversation::ReminderWake::Running => "Delivered to running run",
            conversation::ReminderWake::Restored => "Opened receiving run",
        };
        if ui
            .link(link)
            .on_hover_text(r.receiver_run.as_str())
            .clicked()
        {
            effects.push(Effect::OpenRun(RunPane {
                thread: message.thread.clone(),
                run: r.receiver_run.clone(),
                name: "Reminder receiver".into(),
                child: false,
            }));
        }
        if ui
            .button("Re-register…")
            .on_hover_text("Open the reminders form with this text and repeat")
            .clicked()
        {
            effects.push(Effect::Reminder(Intent::Reregister {
                thread: message.thread.clone(),
                id: r.management_id.clone(),
            }));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::features::FeatureError;
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };
    use workbench_protocol::{
        conversation::*,
        ids::{ReminderId, RunId},
        views::{MessageRole, Page},
        wire::{Revision, Sequence},
    };

    fn target(thread: &str) -> Target {
        (
            ProjectId::new("project").unwrap(),
            ThreadId::new(thread).unwrap(),
        )
    }
    fn item() -> ReminderView {
        ReminderView {
            id: ReminderId::new("reminder-1").unwrap(),
            management_id: ReminderId::new("reminder-1").unwrap(),
            body: "Review the results".into(),
            creator: ReminderCreator::Human,
            due_at: UnixMillis(1_808_000_000_000),
            state: ReminderState::Pending,
            revision: Revision(2),
            held: Some(ReminderHold::Archived),
            failure: None,
            delivery: None,
            repeat: None,
        }
    }
    fn page() -> ReminderPage {
        ReminderPage {
            summary: ThreadReminderSummary {
                active_count: 1,
                next_due_at: Some(item().due_at),
                held_count: 1,
                held: Some(ReminderHold::Archived),
                ..Default::default()
            },
            default_zone: ReminderDefaultZone {
                name: "UTC".into(),
                origin: ReminderZoneOrigin::Host,
            },
            reminders: Page {
                items: vec![item()],
                next_cursor: None,
                snapshot_revision: Revision(2),
            },
        }
    }
    fn reply() -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Conversation(ConversationReply::Reminders(
            page(),
        ))))
    }

    #[test]
    fn reminder_hover_is_cached_until_a_matching_change_and_its_reply_is_scoped() {
        let a = target("thread-a");
        let b = target("thread-b");
        let mut model = Model {
            target: Some(a.clone()),
            ..Default::default()
        };
        assert!(model.hover.is_none());
        model.hover(b.clone());
        assert_eq!(model.hover.take(), Some(b.clone()));
        model.hover_pending = Some((1, b.clone()));
        model.hover(b.clone());
        assert!(model.hover.is_none());
        model.reply(1, reply());
        assert!(model.preview(&a.0, &a.1).is_none());
        assert_eq!(model.preview(&b.0, &b.1), Some("Review the results"));
        model.reminder_changed(&a.1);
        model.hover(b.clone());
        assert!(model.hover.is_none());
        model.reminder_changed(&b.1);
        model.hover(b.clone());
        assert_eq!(model.hover.take(), Some(b));
        model.reset();
        model.reply(1, reply());
        assert!(model.hover_previews.is_empty());
    }

    #[test]
    fn reminder_late_reply_after_selection_reset_does_not_enable_registration() {
        let a = target("thread-a");
        let b = target("thread-b");
        let mut model = Model {
            target: Some(a),
            pending: Some((1, ReminderListStatus::Active, false)),
            ..Default::default()
        };
        model.reset();
        model.target = Some(b.clone());
        model.pending = Some((2, ReminderListStatus::Active, false));
        model.reply(1, reply());
        assert!(model.active.is_none());
        model.reply(2, reply());
        assert!(!model.active.as_ref().unwrap().summary.can_schedule);
        assert_eq!(model.preview(&b.0, &b.1), Some("Review the results"));
        model.enqueue(Intent::Cancel(
            CancelReminder {
                project: b.0.clone(),
                thread: b.1.clone(),
                id: item().id,
            },
            item().id,
        ));
        assert!(model.busy());
        let mut tag = 2;
        assert_eq!(model.cancels.send(&b, &mut tag), Some(item().id));
    }

    #[test]
    fn reminder_card_and_projects_badges_show_confirmed_delivery_and_hold() {
        let run = RunId::new("run-1").unwrap();
        let row = CommittedMessage {
            agent_input: None,
            thread: target("thread-a").1,
            run: run.clone(),
            index: Sequence(5),
            role: MessageRole::Reminder,
            content: MessageContent::Inline { text: item().body },
            submission_id: None,
            context_len: None,
            tool: None,
            presentation: None,
            compaction: None,
            reminder: Some(Box::new(ReminderDeliveryView {
                id: item().id,
                management_id: item().management_id,
                creator: ReminderCreator::Human,
                due_at: UnixMillis(1_808_000_000_000),
                delivered_at: UnixMillis(1_808_000_003_000),
                late_ms: 3000,
                delay_reason: Some(ReminderDelayReason::Archived),
                receiver_run: run,
                wake: ReminderWake::Running,
                occurrences: None,
            })),
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(640.0, 380.0))
            .build_ui(|ui| {
                card(ui, &row, &mut Vec::new());
                badges(ui, page().summary, None);
                let mut stopped = page().summary;
                stopped.held = Some(ReminderHold::Stopped);
                stopped.failed_count = 1;
                badges(ui, stopped, None);
            });
        harness.run_steps(2);
        for label in [
            "Reminder fired",
            "Review the results",
            "3.0 s late · Held while archived",
            "Created by you",
            "Delivered to running run",
            "Held: archived",
            "Held: stopped",
            "Failed: 1",
        ] {
            harness.get_by_label(label);
        }
    }

    #[test]
    fn reminder_archive_popover_explains_delivery_and_can_cancel_without_scheduling() {
        let (project, thread) = target("archive");
        let model = Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(page()),
            ..Default::default()
        };
        let mut effects = Vec::new();
        {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(640.0, 480.0))
                .build_ui(|ui| trigger(ui, &model, &project, &thread, &mut effects));
            harness.get_by_label("Reminders").click();
            harness.run_steps(2);
            harness.get_by_label(EXPLANATION);
            harness.get_by_label("Held: archived");
            assert!(harness.query_by_label("Schedule reminder").is_none());
            harness.get_by_label("Cancel").click();
            harness.run_steps(2);
        }
        assert!(
            matches!(&effects[..], [Effect::Reminder(Intent::Cancel(request, _))]
            if request.project == project && request.thread == thread && request.id == item().id)
        );
    }

    fn template(active: bool) -> ReminderTemplate {
        ReminderTemplate {
            id: ReminderId::new("series-1").unwrap(),
            active,
            creator: ReminderCreator::Agent {
                run: RunId::new("run-9").unwrap(),
                role: "orchestrator".into(),
            },
            body: "Check CI".into(),
            timing: ReminderTiming::Repeat {
                rule: "Mon-Fri 09:00".into(),
                timezone: Some("Asia/Tokyo".into()),
                end: ReminderEnd::Count { count: 6 },
            },
            zone_origin: Some(ReminderZoneOrigin::Host),
        }
    }
    fn template_input() -> form::PreviewInput {
        form::PreviewInput {
            rule: "Mon-Fri 09:00".into(),
            timezone: Some("Asia/Tokyo".into()),
            end: ReminderEnd::Count { count: 6 },
        }
    }
    fn valid_preview() -> ReminderSchedulePreview {
        ReminderSchedulePreview::Valid {
            rule: "Mon-Fri 09:00".into(),
            timezone: Some("Asia/Tokyo".into()),
            zone_origin: Some(ReminderZoneOrigin::Host),
            occurrences: 6,
            upcoming: vec![UnixMillis(1_808_000_000_000), UnixMillis(1_808_086_400_000)],
            last: UnixMillis(1_808_500_000_000),
            now: UnixMillis(1_807_000_000_000),
        }
    }
    fn schedulable_page() -> ReminderPage {
        let mut page = page();
        page.summary.can_schedule = true;
        page.summary.held = None;
        page.default_zone.name = "Asia/Tokyo".into();
        page.reminders.items[0].held = None;
        page
    }
    fn command_ok(result: ConversationResult) -> FeatureReply {
        FeatureReply::Command(Ok(workbench_protocol::commands::CommandReply::with_result(
            workbench_protocol::commands::CommandResult::Conversation(result),
        )))
    }
    fn cancelled() -> ConversationResult {
        ConversationResult::ReminderCancelled {
            id: ReminderId::new("series-1").unwrap(),
            state: ReminderState::Cancelled,
            revision: Revision(4),
        }
    }
    fn scheduled() -> ConversationResult {
        ConversationResult::ReminderScheduled {
            id: ReminderId::new("series-2").unwrap(),
            state: ReminderState::Scheduled,
            revision: Revision(1),
            now: UnixMillis(1_807_000_000_000),
            due_at: UnixMillis(1_808_000_000_000),
            repeat: None,
        }
    }
    fn template_reply(template: ReminderTemplate) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Conversation(
            ConversationReply::ReminderTemplate(template),
        )))
    }

    #[test]
    fn registering_again_reads_the_registration_first_and_changes_nothing_by_opening_the_form() {
        let (project, thread) = target("thread-a");
        let mut model = Model {
            target: Some((project, thread.clone())),
            active: Some(schedulable_page()),
            ..Default::default()
        };
        model.enqueue(Intent::Reregister {
            thread: ThreadId::new("another-thread").unwrap(),
            id: ReminderId::new("series-1").unwrap(),
        });
        assert!(model.template_request.is_none(), "another thread's card");
        model.enqueue(Intent::Reregister {
            thread,
            id: ReminderId::new("series-1").unwrap(),
        });
        let request = model
            .template_request
            .take()
            .expect("a read of the template");
        model.template_pending = Some((4, request));
        model.reply(4, template_reply(template(true)));
        let prefill = model.prefill.as_ref().expect("the form's starting point");
        assert!(prefill.template.active && !prefill.original_cancelled);
        assert!(model.open_token.is_some());
        assert!(model.outbox.is_none() && model.chain.is_none() && !model.busy());
    }

    #[test]
    fn a_thread_that_cannot_schedule_says_so_instead_of_opening_a_form() {
        let (project, thread) = target("thread-a");
        let mut model = Model {
            target: Some((project, thread.clone())),
            active: Some(page()),
            ..Default::default()
        };
        model.enqueue(Intent::Reregister {
            thread,
            id: ReminderId::new("series-1").unwrap(),
        });
        assert!(model.template_request.is_none() && model.prefill.is_none());
        assert!(model.error.is_some() && model.open_token.is_some());
    }

    #[test]
    fn replacing_cancels_first_and_registers_only_after_the_core_confirms_the_cancel() {
        let (project, thread) = target("thread-a");
        let mut model = Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(schedulable_page()),
            prefill: Some(Prefill {
                token: "t".into(),
                template: template(true),
                original_cancelled: false,
            }),
            ..Default::default()
        };
        let schedule = ScheduleReminder {
            project: project.clone(),
            thread: thread.clone(),
            client_operation_id: "op-new".into(),
            timing: ReminderTiming::Once {
                due_at: UnixMillis(1_808_000_000_000),
            },
            body: "Check CI".into(),
        };
        let cancel = CancelReminder {
            project,
            thread,
            id: ReminderId::new("series-1").unwrap(),
        };
        model.enqueue(Intent::Replace(cancel.clone(), schedule.clone()));
        assert!(matches!(
            model.outbox.take(),
            Some((ConversationCommand::CancelReminder(_), None))
        ));
        assert!(model.busy(), "a second click does nothing meanwhile");
        model.mutation = Some((7, None));
        model.reply(7, command_ok(cancelled()));
        // Only now is the new registration sent, with the form's own operation id.
        assert!(matches!(
            &model.outbox,
            Some((ConversationCommand::ScheduleReminder(sent), Some(op)))
                if sent == &schedule && op == "op-new"
        ));
        assert!(model.prefill.as_ref().unwrap().original_cancelled);
        // The registration fails after the cancel: the original stays cancelled, the draft
        // stays, nothing is brought back.
        model.outbox = None;
        model.mutation = Some((8, Some("op-new".into())));
        model.reply(8, FeatureReply::Command(Err(FeatureError::new("busy"))));
        assert!(
            model
                .error
                .as_deref()
                .unwrap()
                .contains("original is cancelled")
        );
        assert!(model.prefill.is_some() && model.outbox.is_none() && !model.busy());
        // The same registration goes again, and then the form is finished.
        model.enqueue(Intent::Schedule(schedule));
        assert!(model.outbox.take().is_some());
        model.mutation = Some((9, Some("op-new".into())));
        model.reply(9, command_ok(scheduled()));
        assert!(model.prefill.is_none() && model.completed.as_deref() == Some("op-new"));
    }

    #[test]
    fn a_failed_cancel_registers_nothing_and_rereads_whether_the_original_is_still_active() {
        let (project, thread) = target("thread-a");
        let mut model = Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(schedulable_page()),
            prefill: Some(Prefill {
                token: "t".into(),
                template: template(true),
                original_cancelled: false,
            }),
            ..Default::default()
        };
        let schedule = ScheduleReminder {
            project: project.clone(),
            thread: thread.clone(),
            client_operation_id: "op-new".into(),
            timing: ReminderTiming::Once {
                due_at: UnixMillis(1_808_000_000_000),
            },
            body: "Check CI".into(),
        };
        model.enqueue(Intent::Replace(
            CancelReminder {
                project,
                thread,
                id: ReminderId::new("series-1").unwrap(),
            },
            schedule,
        ));
        model.outbox = None;
        model.mutation = Some((7, None));
        model.reply(
            7,
            FeatureReply::Command(Err(FeatureError::outcome_unknown("lost"))),
        );
        assert!(model.outbox.is_none() && model.chain.is_none());
        assert!(!model.prefill.as_ref().unwrap().original_cancelled);
        let request = model.template_request.take().expect("a re-read");
        assert!(request.refresh);
        model.template_pending = Some((8, request));
        model.reply(8, template_reply(template(false)));
        let prefill = model.prefill.as_ref().unwrap();
        assert!(
            !prefill.template.active,
            "now only the new one is registered"
        );
        assert_eq!(prefill.token, "t", "the draft is not refilled");
    }

    #[test]
    fn a_reading_of_the_rule_is_shown_only_for_the_input_it_answers() {
        let (project, thread) = target("thread-a");
        let mut model = Model {
            target: Some((project.clone(), thread.clone())),
            ..Default::default()
        };
        let first = template_input();
        let mut second = template_input();
        second.rule = "every 3h".into();
        model.preview_pending = Some((3, first.clone()));
        model.enqueue(Intent::Preview(
            (project.clone(), thread.clone()),
            first.clone(),
        ));
        assert!(model.preview_request.is_none(), "already being read");
        model.enqueue(Intent::Preview((project, thread), second.clone()));
        assert_eq!(model.preview_request.as_ref(), Some(&second));
        assert!(model.owns(3));
        model.reply(
            3,
            FeatureReply::Query(Ok(QueryReply::Conversation(
                ConversationReply::ReminderSchedulePreview(valid_preview()),
            ))),
        );
        assert!(model.preview_for(&first).is_some());
        assert!(
            model.preview_for(&second).is_none(),
            "the newer input has no reading yet"
        );
        assert!(
            !model.owns(3),
            "a late copy of the answer is not taken again"
        );
    }

    #[test]
    fn a_row_whose_data_cannot_be_read_offers_neither_cancel_nor_registering_again() {
        let (project, thread) = target("thread-a");
        let mut broken = item();
        broken.held = None;
        broken.body = "Invalid reminder data".into();
        broken.repeat = Some(ReminderRepeatView::Invalid);
        let mut fine = item();
        fine.held = None;
        fine.id = ReminderId::new("reminder-2").unwrap();
        fine.management_id = fine.id.clone();
        let mut shown = schedulable_page();
        shown.reminders.items = vec![broken, fine];
        let model = Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(shown),
            ..Default::default()
        };
        let mut effects = Vec::new();
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(700.0, 700.0))
            .build_ui(|ui| trigger(ui, &model, &project, &thread, &mut effects));
        harness.get_by_label("Reminders").click();
        harness.run_steps(3);
        harness.get_by_label("↻ Invalid reminder data");
        assert_eq!(harness.get_all_by_label("Cancel").count(), 1);
        assert_eq!(harness.get_all_by_label("Re-register…").count(), 1);
    }

    #[test]
    fn the_form_registers_again_as_a_human_and_sends_only_what_the_core_has_read() {
        let (project, thread) = target("thread-a");
        let mut model = Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(schedulable_page()),
            prefill: Some(Prefill {
                token: "t".into(),
                template: template(true),
                original_cancelled: false,
            }),
            open_token: Some("open".into()),
            ..Default::default()
        };
        let mut effects = Vec::new();
        {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(700.0, 900.0))
                .build_ui(|ui| trigger(ui, &model, &project, &thread, &mut effects));
            harness.run_steps(3);
            harness.get_by_label("New registration by: you (Human)");
            harness.get_by_label("Originally registered by orchestrator");
            harness.get_by_label(
                "The original is still active. It is cancelled first, then the new one is registered.",
            );
            harness.get_by_label("Reading the rule…");
            assert!(
                harness
                    .get_by_label("Cancel original and schedule")
                    .accesskit_node()
                    .data()
                    .is_disabled(),
                "nothing can be sent before the core has read the rule"
            );
        }
        model.preview = Some((template_input(), Ok(valid_preview())));
        effects.clear();
        {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(700.0, 900.0))
                .build_ui(|ui| trigger(ui, &model, &project, &thread, &mut effects));
            harness.run_steps(3);
            harness.get_by_label("✓ Mon-Fri 09:00 · 6 times");
            harness.get_by_label("Cancel original and schedule").click();
            harness.run_steps(2);
        }
        let Some(Effect::Reminder(Intent::Replace(cancel, schedule))) = effects
            .iter()
            .find(|effect| matches!(effect, Effect::Reminder(Intent::Replace(..))))
        else {
            panic!("a replace among {} effects", effects.len())
        };
        assert_eq!(cancel.id.as_str(), "series-1");
        assert_eq!(schedule.body, "Check CI");
        assert_eq!(
            schedule.timing,
            ReminderTiming::Repeat {
                rule: "Mon-Fri 09:00".into(),
                timezone: Some("Asia/Tokyo".into()),
                end: ReminderEnd::Count { count: 6 },
            }
        );
    }

    #[test]
    fn a_rule_the_core_refuses_shows_its_message_and_cannot_be_sent() {
        let (project, thread) = target("thread-a");
        let model = Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(schedulable_page()),
            prefill: Some(Prefill {
                token: "t".into(),
                template: template(false),
                original_cancelled: false,
            }),
            open_token: Some("open".into()),
            preview: Some((
                template_input(),
                Ok(ReminderSchedulePreview::Invalid {
                    code: "invalid_rule".into(),
                    message: "the shortest interval is 60 minutes (`every 1h`)".into(),
                }),
            )),
            ..Default::default()
        };
        let mut effects = Vec::new();
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(700.0, 900.0))
            .build_ui(|ui| trigger(ui, &model, &project, &thread, &mut effects));
        harness.run_steps(3);
        harness.get_by_label("the shortest interval is 60 minutes (`every 1h`)");
        harness.get_by_label("The original has ended. Only the new one is registered.");
        assert!(
            harness
                .get_by_label("Schedule reminder")
                .accesskit_node()
                .data()
                .is_disabled()
        );
    }

    #[test]
    fn the_card_offers_registering_again_for_its_series() {
        let run = RunId::new("run-1").unwrap();
        let row = CommittedMessage {
            agent_input: None,
            thread: target("thread-a").1,
            run: run.clone(),
            index: Sequence(5),
            role: MessageRole::Reminder,
            content: MessageContent::Inline { text: item().body },
            submission_id: None,
            context_len: None,
            tool: None,
            presentation: None,
            compaction: None,
            reminder: Some(Box::new(ReminderDeliveryView {
                id: ReminderId::new("series-1-3").unwrap(),
                management_id: ReminderId::new("series-1").unwrap(),
                creator: ReminderCreator::Human,
                due_at: UnixMillis(1_808_000_000_000),
                delivered_at: UnixMillis(1_808_000_003_000),
                late_ms: 0,
                delay_reason: None,
                receiver_run: run,
                wake: ReminderWake::Running,
                occurrences: Some(ReminderOccurrences {
                    first_index: 1,
                    last_index: 4,
                    covered_count: 4,
                    last_due_at: UnixMillis(1_808_010_800_000),
                }),
            })),
        };
        let mut effects = Vec::new();
        {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(640.0, 380.0))
                .build_ui(|ui| card(ui, &row, &mut effects));
            harness.run_steps(2);
            harness.get_by_label_contains("Covers 4 scheduled times");
            harness.get_by_label("Re-register…").click();
            harness.run_steps(2);
        }
        assert!(matches!(
            &effects[..],
            [Effect::Reminder(Intent::Reregister { thread, id })]
                if thread.as_str() == "thread-a" && id.as_str() == "series-1"
        ));
    }

    #[test]
    fn the_core_is_asked_about_a_rule_only_after_it_has_rested() {
        let (project, thread) = target("thread-a");
        let model = Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(schedulable_page()),
            prefill: Some(Prefill {
                token: "t".into(),
                template: template(false),
                original_cancelled: false,
            }),
            open_token: Some("open".into()),
            ..Default::default()
        };
        // The harness's clock is simulated: what is compared is the time of the frames.
        let first_frame = std::cell::Cell::new(None);
        let asked = std::cell::RefCell::new(Vec::new());
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(700.0, 900.0))
            .build_ui(|ui| {
                let time = ui.input(|i| i.time);
                first_frame.set(first_frame.get().or(Some(time)));
                let mut effects = Vec::new();
                trigger(ui, &model, &project, &thread, &mut effects);
                for effect in effects {
                    if let Effect::Reminder(Intent::Preview(_, input)) = effect {
                        asked.borrow_mut().push((time, input));
                    }
                }
            });
        for _ in 0..40 {
            harness.step();
        }
        let asked = asked.borrow();
        let (asked_at, input) = asked
            .first()
            .expect("the rule is asked about once it rests");
        assert_eq!(input, &template_input());
        assert!(asked_at - first_frame.get().unwrap() >= form::DEBOUNCE_SECS);
    }

    fn preview_reply(preview: ReminderSchedulePreview) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Conversation(
            ConversationReply::ReminderSchedulePreview(preview),
        )))
    }

    #[test]
    fn an_original_is_not_cancelled_when_the_core_no_longer_accepts_the_rule() {
        let (project, thread) = target("thread-a");
        let mut model = Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(schedulable_page()),
            prefill: Some(Prefill {
                token: "t".into(),
                template: template(true),
                original_cancelled: false,
            }),
            // Read when the form was filled in: the rule had an occurrence before its end.
            preview: Some((template_input(), Ok(valid_preview()))),
            ..Default::default()
        };
        let input = template_input();
        let replace = |model: &mut Model| {
            model.enqueue(Intent::Replace(
                CancelReminder {
                    project: project.clone(),
                    thread: thread.clone(),
                    id: ReminderId::new("series-1").unwrap(),
                },
                ScheduleReminder {
                    project: project.clone(),
                    thread: thread.clone(),
                    client_operation_id: "op-new".into(),
                    timing: ReminderTiming::Repeat {
                        rule: input.rule.clone(),
                        timezone: input.timezone.clone(),
                        end: input.end,
                    },
                    body: "Check CI".into(),
                },
            ));
        };
        // The click sends nothing but a new reading of the rule.
        replace(&mut model);
        assert!(model.outbox.is_none() && model.busy());
        let mut tag = 10;
        assert_eq!(model.take_verification(&mut tag).as_ref(), Some(&input));
        assert!(model.owns(11));
        // The core's clock has since passed the last occurrence: nothing is cancelled, and
        // the form shows the refusal in place of the stale reading.
        model.reply(
            11,
            preview_reply(ReminderSchedulePreview::Invalid {
                code: "schedule_no_occurrence".into(),
                message: "no occurrence falls inside the requested range".into(),
            }),
        );
        assert!(model.outbox.is_none() && model.chain.is_none() && !model.busy());
        assert!(
            model
                .error
                .as_deref()
                .unwrap()
                .starts_with("Nothing was cancelled")
        );
        assert!(matches!(
            model.preview_for(&input),
            Some(Ok(ReminderSchedulePreview::Invalid { .. }))
        ));
        // A rule the core still accepts goes on to the cancel, then the registration.
        model.error = None;
        replace(&mut model);
        assert!(model.take_verification(&mut tag).is_some());
        model.reply(12, preview_reply(valid_preview()));
        assert!(matches!(
            &model.outbox,
            Some((ConversationCommand::CancelReminder(cancel), None)) if cancel.id.as_str() == "series-1"
        ));
        assert!(model.chain.is_some());
    }

    #[test]
    fn the_popup_stays_inside_a_window_of_the_minimum_height() {
        let (project, thread) = target("thread-a");
        let item = |n: u32| {
            let mut view = item();
            view.id = ReminderId::new(format!("reminder-{n}")).unwrap();
            view.management_id = view.id.clone();
            view.held = None;
            view.state = ReminderState::Scheduled;
            view
        };
        let mut page = schedulable_page();
        page.reminders.items = (1..=8).map(item).collect();
        page.summary.active_count = 8;
        let model = Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(page),
            prefill: Some(Prefill {
                token: "t".into(),
                template: template(true),
                original_cancelled: false,
            }),
            open_token: Some("open".into()),
            preview: Some((template_input(), Ok(valid_preview()))),
            ..Default::default()
        };
        for at_bottom in [false, true] {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(520.0, 600.0))
                .build_ui(|ui| {
                    let layout = if at_bottom {
                        egui::Layout::bottom_up(egui::Align::Min)
                    } else {
                        egui::Layout::top_down(egui::Align::Min)
                    };
                    ui.with_layout(layout, |ui| {
                        trigger(ui, &model, &project, &thread, &mut Vec::new());
                    });
                });
            harness.run_steps(5);
            let popup = harness.ctx.memory(|memory| {
                memory
                    .layer_ids()
                    .filter(|layer| layer.order == egui::Order::Foreground)
                    .filter_map(|layer| memory.area_rect(layer.id))
                    .reduce(|a, b| a.union(b))
            });
            let popup = popup.expect("the popup is open");
            assert!(
                popup.top() >= -0.5 && popup.bottom() <= 600.5,
                "bottom={at_bottom}: {popup:?}"
            );
            // What does not fit is reached by scrolling the popup.
            let inside = |harness: &Harness<'_, ()>| {
                let button = harness.get_by_label("Cancel original and schedule").rect();
                button.top() >= popup.top() && button.bottom() <= popup.bottom()
            };
            assert!(
                popup.height() < 600.0,
                "the popup is smaller than the window"
            );
            for _ in 0..30 {
                if inside(&harness) {
                    break;
                }
                harness.hover_at(popup.center());
                harness.event(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -120.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                });
                harness.run_steps(2);
            }
            assert!(
                inside(&harness),
                "bottom={at_bottom}: the submit button is reachable"
            );
        }
    }

    fn recurring(
        id: &str,
        body: &str,
        creator: ReminderCreator,
        repeat: ReminderRepeatView,
    ) -> ReminderView {
        let mut view = item();
        view.id = ReminderId::new(id).unwrap();
        view.management_id = view.id.clone();
        view.body = body.into();
        view.creator = creator;
        view.state = ReminderState::Scheduled;
        view.held = None;
        view.repeat = Some(repeat);
        view
    }

    fn agent() -> ReminderCreator {
        ReminderCreator::Agent {
            run: RunId::new("run-9").unwrap(),
            role: "orchestrator".into(),
        }
    }

    /// Screens of the reminders surface for review, written when
    /// `EVORCH_REMINDERS_CAPTURE` names a directory.
    #[test]
    #[ignore = "writes screenshots when EVORCH_REMINDERS_CAPTURE names a directory"]
    fn capture_the_reminder_screens() {
        use crate::theme::style::{ThemePreset, install_preset};
        use egui::accesskit::Role;
        let Ok(dir) = std::env::var("EVORCH_REMINDERS_CAPTURE") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let (project, thread) = target("thread-a");
        let upcoming = {
            let mut page = schedulable_page();
            let mut once = item();
            once.held = None;
            once.state = ReminderState::Scheduled;
            once.creator = agent();
            once.body = "Measure memory 24h after the #1093 merge".into();
            once.due_at = UnixMillis(1_808_010_000_000);
            let weekdays = recurring(
                "series-1",
                "Collect last night's CI failures, rerun flaky tests and file issues",
                ReminderCreator::Human,
                ReminderRepeatView::Valid {
                    rule: "Mon-Fri 09:00".into(),
                    timezone: Some("Asia/Tokyo".into()),
                    zone_origin: Some(ReminderZoneOrigin::Host),
                    end: ReminderEnd::Count { count: 10 },
                    occurrence: 3,
                },
            );
            let six_hours = recurring(
                "series-2",
                "Check whether #1387 reproduces on main",
                agent(),
                ReminderRepeatView::Valid {
                    rule: "every 6h".into(),
                    timezone: None,
                    zone_origin: None,
                    end: ReminderEnd::Until {
                        until: UnixMillis(1_808_500_000_000),
                    },
                    occurrence: 2,
                },
            );
            let mut six_hours = six_hours;
            six_hours.due_at = UnixMillis(1_808_050_000_000);
            let mut broken = recurring(
                "series-3",
                "Invalid reminder data",
                ReminderCreator::Human,
                ReminderRepeatView::Invalid,
            );
            broken.due_at = UnixMillis(1_808_100_000_000);
            page.reminders.items = vec![once, weekdays, six_hours, broken];
            page.summary.active_count = 4;
            page
        };
        let history = {
            let mut page = schedulable_page();
            let mut delivered = recurring(
                "series-1-4",
                "Collect last night's CI failures, rerun flaky tests and file issues",
                ReminderCreator::Human,
                ReminderRepeatView::Valid {
                    rule: "Mon-Fri 09:00".into(),
                    timezone: Some("Asia/Tokyo".into()),
                    zone_origin: Some(ReminderZoneOrigin::Host),
                    end: ReminderEnd::Count { count: 10 },
                    occurrence: 1,
                },
            );
            delivered.management_id = ReminderId::new("series-1").unwrap();
            delivered.state = ReminderState::Delivered;
            delivered.delivery = Some(ReminderDeliveryView {
                id: delivered.id.clone(),
                management_id: delivered.management_id.clone(),
                creator: ReminderCreator::Human,
                due_at: delivered.due_at,
                delivered_at: UnixMillis(1_808_000_900_000),
                late_ms: 900_000,
                delay_reason: None,
                receiver_run: RunId::new("run-1").unwrap(),
                wake: ReminderWake::Restored,
                occurrences: Some(ReminderOccurrences {
                    first_index: 1,
                    last_index: 4,
                    covered_count: 4,
                    last_due_at: UnixMillis(1_808_010_800_000),
                }),
            });
            let mut cancelled = recurring(
                "series-5",
                "Draft the weekly release notes",
                agent(),
                ReminderRepeatView::Valid {
                    rule: "every 1d".into(),
                    timezone: None,
                    zone_origin: None,
                    end: ReminderEnd::Count { count: 3 },
                    occurrence: 1,
                },
            );
            cancelled.state = ReminderState::Cancelled;
            page.reminders.items = vec![delivered, cancelled];
            page
        };
        use chrono::TimeZone as _;
        // 09:00 in Tokyo on a day of April 2027, a Monday being the 19th.
        let tokyo = |day: u32| {
            let at = chrono_tz::Asia::Tokyo
                .with_ymd_and_hms(2027, 4, day, 9, 0, 0)
                .unwrap();
            UnixMillis(u64::try_from(at.timestamp_millis()).unwrap())
        };
        let weekdays_input = form::PreviewInput {
            rule: "Mon-Fri 09:00".into(),
            timezone: None,
            end: ReminderEnd::Count { count: 10 },
        };
        let short_input = form::PreviewInput {
            rule: "every 30m".into(),
            timezone: None,
            end: ReminderEnd::Count { count: 10 },
        };
        let base = |active: ReminderPage| Model {
            target: Some((project.clone(), thread.clone())),
            active: Some(active),
            ..Default::default()
        };
        for (theme, preset) in [
            ("graphite", ThemePreset::Graphite),
            ("tokyo-night", ThemePreset::TokyoNight),
        ] {
            let size = std::cell::Cell::new((980.0_f32, false));
            let shoot = |name: &str, model: &Model, setup: &dyn Fn(&mut Harness<'_, ()>)| {
                let mut effects = Vec::new();
                let (height, at_bottom) = size.get();
                let mut harness = Harness::builder()
                    .allow_missing_glyphs()
                    .with_size(egui::vec2(520.0, height))
                    .build_ui(|ui| {
                        // The composer's button is at the bottom of the window.
                        let layout = if at_bottom {
                            egui::Layout::bottom_up(egui::Align::Min)
                        } else {
                            egui::Layout::top_down(egui::Align::Min)
                        };
                        ui.with_layout(layout, |ui| {
                            trigger(ui, model, &project, &thread, &mut effects);
                        });
                    });
                install_preset(&harness.ctx, preset);
                harness.get_by_label("Reminders").click();
                harness.run_steps(3);
                setup(&mut harness);
                harness.run_steps(4);
                harness
                    .render()
                    .unwrap()
                    .save(dir.join(format!("{theme}-{name}.png")))
                    .unwrap();
            };
            // The list, upcoming
            shoot("list-upcoming", &base(upcoming.clone()), &|_| {});
            // The list, history
            let mut model = base(upcoming.clone());
            model.want_history = true;
            model.history = Some(history.clone());
            shoot("list-history", &model, &|_| {});
            // A new repeat, read by the core
            let mut model = base(schedulable_page());
            model.preview = Some((
                weekdays_input.clone(),
                Ok(ReminderSchedulePreview::Valid {
                    rule: "Mon-Fri 09:00".into(),
                    timezone: Some("Asia/Tokyo".into()),
                    zone_origin: Some(ReminderZoneOrigin::Host),
                    occurrences: 10,
                    upcoming: vec![tokyo(19), tokyo(20), tokyo(21)],
                    last: tokyo(30),
                    now: UnixMillis(1_808_000_000_000),
                }),
            ));
            shoot("form-repeat-preview", &model, &|harness| {
                harness.get_by_label("Repeat").click();
                harness.run_steps(2);
                harness.get_by_label("Weekdays 09:00").click();
                harness.run_steps(2);
            });
            // A rule the core refuses, with its message
            let mut model = base(schedulable_page());
            model.preview = Some((
                short_input.clone(),
                Ok(ReminderSchedulePreview::Invalid {
                    code: "invalid_rule".into(),
                    message: "the shortest interval is 60 minutes (`every 1h`)".into(),
                }),
            ));
            shoot("form-repeat-error", &model, &|harness| {
                harness.get_by_label("Repeat").click();
                harness.run_steps(2);
                let rule = harness.get_all_by_role(Role::TextInput).next().unwrap();
                rule.focus();
                rule.type_text("every 30m");
                harness.run_steps(2);
            });
            // Registering again from the list, with the original still active
            let mut model = base(upcoming.clone());
            model.prefill = Some(Prefill {
                token: "t".into(),
                template: template(true),
                original_cancelled: false,
            });
            model.preview = Some((
                template_input(),
                Ok(ReminderSchedulePreview::Valid {
                    rule: "Mon-Fri 09:00".into(),
                    timezone: Some("Asia/Tokyo".into()),
                    zone_origin: Some(ReminderZoneOrigin::Host),
                    occurrences: 6,
                    upcoming: vec![tokyo(19), tokyo(20), tokyo(21)],
                    last: tokyo(26),
                    now: UnixMillis(1_808_000_000_000),
                }),
            ));
            shoot("form-reregister", &model, &|_| {});
            // The window at its minimum height, the popup above the composer's button, at
            // the top of its scroll and at the end of it
            size.set((600.0, true));
            shoot("form-reregister-h600", &model, &|_| {});
            shoot("form-reregister-h600-scrolled", &model, &|harness| {
                for _ in 0..30 {
                    harness.hover_at(egui::pos2(250.0, 300.0));
                    harness.event(egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -200.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Wheel,
                        modifiers: egui::Modifiers::NONE,
                    });
                    harness.run_steps(2);
                }
            });
            size.set((980.0, false));
        }
        // The card in the conversation
        for (theme, preset) in [
            ("graphite", ThemePreset::Graphite),
            ("tokyo-night", ThemePreset::TokyoNight),
        ] {
            let run = RunId::new("run-1").unwrap();
            let row = CommittedMessage {
                agent_input: None,
                thread: thread.clone(),
                run: run.clone(),
                index: Sequence(5),
                role: MessageRole::Reminder,
                content: MessageContent::Inline {
                    text: "Collect last night's CI failures, rerun flaky tests and file issues"
                        .into(),
                },
                submission_id: None,
                context_len: None,
                tool: None,
                presentation: None,
                compaction: None,
                reminder: Some(Box::new(ReminderDeliveryView {
                    id: ReminderId::new("series-1-4").unwrap(),
                    management_id: ReminderId::new("series-1").unwrap(),
                    creator: ReminderCreator::Human,
                    due_at: UnixMillis(1_808_000_000_000),
                    delivered_at: UnixMillis(1_808_008_400_000),
                    late_ms: 8_400_000,
                    delay_reason: Some(ReminderDelayReason::Stopped),
                    receiver_run: run,
                    wake: ReminderWake::Restored,
                    occurrences: Some(ReminderOccurrences {
                        first_index: 1,
                        last_index: 4,
                        covered_count: 4,
                        last_due_at: UnixMillis(1_808_010_800_000),
                    }),
                })),
            };
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(560.0, 230.0))
                .build_ui(|ui| card(ui, &row, &mut Vec::new()));
            install_preset(&harness.ctx, preset);
            harness.run_steps(3);
            harness
                .render()
                .unwrap()
                .save(dir.join(format!("{theme}-card.png")))
                .unwrap();
        }
    }
}
