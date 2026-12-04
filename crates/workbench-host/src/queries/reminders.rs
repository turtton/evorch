use storage::reminders as store;
use workbench_protocol::{
    conversation as wire,
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    ids::{ReminderId, RunId},
    wire::{Revision, UnixMillis},
};

pub(crate) fn time(ns: i64) -> UnixMillis {
    UnixMillis((ns.max(0) / 1_000_000) as u64)
}

pub(crate) fn unavailable() -> WorkbenchError {
    WorkbenchError::new(
        ErrorCode::StorageUnavailable,
        "reminder storage is unavailable",
        RetryAdvice::Never,
    )
}

pub(crate) fn id(id: &str) -> Result<ReminderId, WorkbenchError> {
    ReminderId::new(id).map_err(|_| unavailable())
}

pub(crate) fn body(text: &str) -> String {
    let mut masked = super::masked(text);
    masked.truncate(masked.floor_char_boundary(wire::MAX_REMINDER_BODY_BYTES));
    masked
}

pub(crate) fn state(state: store::ReminderState) -> wire::ReminderState {
    match state {
        store::ReminderState::Scheduled => wire::ReminderState::Scheduled,
        store::ReminderState::Pending => wire::ReminderState::Pending,
        store::ReminderState::Delivered => wire::ReminderState::Delivered,
        store::ReminderState::Cancelled => wire::ReminderState::Cancelled,
        store::ReminderState::Failed => wire::ReminderState::Failed,
    }
}

fn creator(creator: &store::ReminderCreator) -> Result<wire::ReminderCreator, WorkbenchError> {
    Ok(match creator {
        store::ReminderCreator::Human => wire::ReminderCreator::Human,
        store::ReminderCreator::Agent { run_id, role } => wire::ReminderCreator::Agent {
            run: RunId::new(run_id).map_err(|_| unavailable())?,
            role: super::protected_text(role, 256),
        },
    })
}

pub(crate) fn summary(
    counts: &store::ReminderCounts,
    archived: bool,
    can_schedule: bool,
) -> wire::ThreadReminderSummary {
    let held = match (counts.active != 0, archived, counts.stopped) {
        (true, true, _) => Some(wire::ReminderHold::Archived),
        (true, false, true) => Some(wire::ReminderHold::Stopped),
        _ => None,
    };
    wire::ThreadReminderSummary {
        active_count: counts.active,
        next_due_at: counts.next_ns.map(time),
        held_count: if held.is_some() { counts.active } else { 0 },
        held,
        failed_count: counts.failed,
        has_history: counts.history,
        can_schedule: !archived && can_schedule,
    }
}

pub(crate) fn delivery(r: &store::Reminder) -> Result<wire::ReminderDeliveryView, WorkbenchError> {
    let delivered = r.delivered_at_ns.ok_or_else(unavailable)?;
    let late_ns = delivered.saturating_sub(r.due_at_ns).max(0);
    let reason = match r.delay_reason {
        Some(store::ReminderDelay::StartupOverdue) => {
            Some(wire::ReminderDelayReason::StartupOverdue)
        }
        Some(store::ReminderDelay::Archived) => Some(wire::ReminderDelayReason::Archived),
        Some(store::ReminderDelay::Stopped) => Some(wire::ReminderDelayReason::Stopped),
        Some(store::ReminderDelay::TurnBoundary) => Some(wire::ReminderDelayReason::TurnBoundary),
        Some(store::ReminderDelay::Retry) => Some(wire::ReminderDelayReason::Retry),
        None => (late_ns > 0).then_some(wire::ReminderDelayReason::LateDelivery),
    };
    Ok(wire::ReminderDeliveryView {
        id: id(&r.id)?,
        creator: creator(&r.creator)?,
        due_at: time(r.due_at_ns),
        delivered_at: time(delivered),
        late_ms: (late_ns / 1_000_000) as u64,
        delay_reason: reason,
        receiver_run: RunId::new(r.receiver_run_id.as_deref().ok_or_else(unavailable)?)
            .map_err(|_| unavailable())?,
        wake: match r.wake_kind.ok_or_else(unavailable)? {
            store::ReminderWake::Running => wire::ReminderWake::Running,
            store::ReminderWake::Restored => wire::ReminderWake::Restored,
        },
    })
}

pub(crate) fn view(
    r: &store::Reminder,
    held: Option<wire::ReminderHold>,
    current_project: &str,
) -> Result<wire::ReminderView, WorkbenchError> {
    let state = state(r.state);
    Ok(wire::ReminderView {
        id: id(&r.id)?,
        body: if current_project == r.project_id {
            body(&r.body)
        } else {
            // A move carries the failure reason, not text from the previous project.
            "[Previous project text hidden]".into()
        },
        creator: creator(&r.creator)?,
        due_at: time(r.due_at_ns),
        state,
        revision: Revision(r.revision),
        held: if state.is_undelivered() { held } else { None },
        failure: r.failure_code.map(|reason| match reason {
            store::ReminderFailure::ProjectChanged => wire::ReminderFailure::ProjectChanged,
            store::ReminderFailure::IneligibleRootRole => wire::ReminderFailure::IneligibleRootRole,
            store::ReminderFailure::InvalidRecurrence => wire::ReminderFailure::InvalidRecurrence,
        }),
        delivery: (state == wire::ReminderState::Delivered)
            .then(|| delivery(r))
            .transpose()?,
    })
}
