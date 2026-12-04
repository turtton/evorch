//! The selected thread's scheduled reminders. Only the core decides when they fire.
use super::{
    features::{FeatureContext, FeatureReply},
    run_tabs::RunPane,
    shell::Effect,
};
use crate::theme::{icons, widgets::accessible};
use chrono::{DateTime, Local, NaiveDateTime, TimeDelta, TimeZone};
use egui::Ui;
use std::collections::BTreeMap;
use workbench_protocol::{
    commands::Command,
    conversation::{
        self, ConversationCommand, ConversationQuery, ConversationReply, ConversationResult,
    },
    ids::{PageCursor, ProjectId, ThreadId},
    queries::{PageRequest, Query, QueryReply},
    views::{CommittedMessage, MessageContent},
    wire::UnixMillis,
};

const EXPLANATION: &str =
    "Fires while evorch is running; late reminders are delivered on next start.";
const LOCAL_INPUT: &str = "%Y-%m-%d %H:%M";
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
    error: Option<String>,
}

#[derive(Debug)]
pub enum Intent {
    Schedule(conversation::ScheduleReminder),
    Cancel(conversation::CancelReminder),
    History(Target, bool),
    NextHistory(Target, PageCursor),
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
        *self = Self::default();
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
            Intent::Cancel(r) => (&r.project, &r.thread),
            Intent::History((p, t), _) | Intent::NextHistory((p, t), _) => (p, t),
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
                self.outbox = Some((ConversationCommand::ScheduleReminder(r), Some(operation)));
            }
            Intent::Cancel(r) if !busy => {
                self.outbox = Some((ConversationCommand::CancelReminder(r), None));
            }
            _ => {}
        }
    }

    fn busy(&self) -> bool {
        self.mutation.is_some() || self.outbox.is_some()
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
        if self.pending.is_some() {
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

    pub(super) fn owns(&self, tag: u64) -> bool {
        self.pending.as_ref().is_some_and(|p| p.0 == tag)
            || self.mutation.as_ref().is_some_and(|p| p.0 == tag)
            || self.hover_pending.as_ref().is_some_and(|p| p.0 == tag)
    }

    pub(super) fn reply(&mut self, tag: u64, reply: FeatureReply) {
        if self.hover_pending.as_ref().is_some_and(|p| p.0 == tag) {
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
        } else if self.mutation.as_ref().is_some_and(|p| p.0 == tag) {
            let (_, operation) = self.mutation.take().unwrap();
            match reply {
                FeatureReply::Command(Ok(reply))
                    if matches!(
                        reply.result.as_deref(),
                        Some(workbench_protocol::commands::CommandResult::Conversation(
                            ConversationResult::ReminderScheduled { .. }
                                | ConversationResult::ReminderCancelled { .. }
                        ))
                    ) =>
                {
                    self.completed = operation;
                    self.dirty = true;
                    self.error = None;
                }
                FeatureReply::Command(Err(error)) => self.error = Some(error.message),
                _ => self.error = Some("The core did not confirm the reminder change".into()),
            }
        }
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

fn local_input(tz: &impl TimeZone, text: &str) -> Result<UnixMillis, &'static str> {
    let naive = NaiveDateTime::parse_from_str(text.trim(), LOCAL_INPUT)
        .map_err(|_| "Enter a date and time as YYYY-MM-DD HH:MM")?;
    let value = tz
        .from_local_datetime(&naive)
        .single()
        .ok_or("That local time is ambiguous or does not exist. Choose a different time.")?;
    Ok(UnixMillis(
        u64::try_from(value.timestamp_millis()).map_err(|_| "Choose a later date")?,
    ))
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

#[derive(Default, Clone)]
struct Draft {
    body: String,
    when: String,
    last_operation: Option<(String, UnixMillis, String)>,
    error: Option<&'static str>,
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
    egui::Popup::menu(&response)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(440.0);
            ui.heading("Reminders");
            ui.label(EXPLANATION);
            if let Some(error) = &model.error {
                ui.label(error);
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
                .max_height(230.0)
                .show(ui, |ui| {
                    let Some(page) = page else {
                        ui.label("Reading reminder history…");
                        return;
                    };
                    if page.reminders.items.is_empty() {
                        ui.label("No reminders");
                    }
                    for r in &page.reminders.items {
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
                                (_, _, conversation::ReminderState::Cancelled) => {
                                    ui.label("Cancelled");
                                }
                                (_, _, conversation::ReminderState::Delivered) => {
                                    ui.label("Delivered");
                                }
                                _ => {}
                            }
                            if r.state.is_undelivered()
                                && ui
                                    .add_enabled(!model.busy(), egui::Button::new("Cancel"))
                                    .clicked()
                            {
                                effects.push(Effect::Reminder(Intent::Cancel(
                                    conversation::CancelReminder {
                                        project: project.clone(),
                                        thread: thread.clone(),
                                        id: r.management_id.clone(),
                                    },
                                )));
                            }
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
            let key = ui
                .id()
                .with(("reminder-draft", project.as_str(), thread.as_str()));
            let mut draft: Draft = ui.data(|d| d.get_temp(key)).unwrap_or_default();
            if draft
                .last_operation
                .as_ref()
                .is_some_and(|op| Some(&op.2) == model.completed.as_ref())
            {
                draft = Draft::default();
            }
            ui.add_enabled_ui(!model.busy(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    let now = Local::now();
                    for (mins, label) in [(30, "In 30 min"), (60, "In 1 hour")] {
                        if ui.button(label).clicked()
                            && let Some(time) = now.checked_add_signed(TimeDelta::minutes(mins))
                        {
                            draft.when = time.format(LOCAL_INPUT).to_string();
                        }
                    }
                    let today = now.date_naive();
                    for (date, hour, label) in [
                        (Some(today), 21, "Tonight 21:00"),
                        (today.succ_opt(), 9, "Tomorrow 09:00"),
                    ] {
                        if ui.button(label).clicked()
                            && let Some(time) = date.and_then(|d| d.and_hms_opt(hour, 0, 0))
                        {
                            draft.when = time.format(LOCAL_INPUT).to_string();
                        }
                    }
                });
                ui.add(
                    egui::TextEdit::singleline(&mut draft.when)
                        .hint_text("YYYY-MM-DD HH:MM (local time)"),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut draft.body)
                        .desired_rows(2)
                        .hint_text("What should the Orchestrator do?"),
                );
                ui.horizontal(|ui| {
                    ui.label(format!("{} / 8 active", summary.active_count));
                    let body_ok = !draft.body.trim().is_empty()
                        && draft.body.len() <= conversation::MAX_REMINDER_BODY_BYTES;
                    if ui
                        .add_enabled(body_ok, egui::Button::new("Schedule reminder"))
                        .clicked()
                    {
                        match local_input(&Local, &draft.when) {
                            Ok(due_at) => {
                                draft.error = None;
                                let stored = draft
                                    .last_operation
                                    .as_ref()
                                    .filter(|v| v.0 == draft.body && v.1 == due_at);
                                let operation = stored.map_or_else(
                                    || uuid::Uuid::new_v4().to_string(),
                                    |v| v.2.clone(),
                                );
                                draft.last_operation =
                                    Some((draft.body.clone(), due_at, operation.clone()));
                                effects.push(Effect::Reminder(Intent::Schedule(
                                    conversation::ScheduleReminder {
                                        project: project.clone(),
                                        thread: thread.clone(),
                                        client_operation_id: operation,
                                        timing: conversation::ReminderTiming::Once { due_at },
                                        body: draft.body.clone(),
                                    },
                                )));
                            }
                            Err(error) => draft.error = Some(error),
                        }
                    }
                });
                if draft.body.len() > conversation::MAX_REMINDER_BODY_BYTES {
                    ui.label("Reminder text must be at most 2,048 bytes");
                }
            });
            if let Some(error) = draft.error {
                ui.label(error);
            }
            ui.data_mut(|d| d.insert_temp(key, draft));
        });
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
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};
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
        model.enqueue(Intent::Cancel(CancelReminder {
            project: b.0.clone(),
            thread: b.1.clone(),
            id: item().id,
        }));
        assert!(model.busy());
        assert!(matches!(
            model.outbox.take(),
            Some((ConversationCommand::CancelReminder(_), None))
        ));
    }

    #[test]
    fn reminder_card_and_projects_badges_show_confirmed_delivery_and_hold() {
        let run = RunId::new("run-1").unwrap();
        let row = CommittedMessage {
            thread: target("thread-a").1,
            run: run.clone(),
            index: Sequence(5),
            role: MessageRole::Reminder,
            content: MessageContent::Inline { text: item().body },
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
            matches!(&effects[..], [Effect::Reminder(Intent::Cancel(request))]
            if request.project == project && request.thread == thread && request.id == item().id)
        );
    }
}
