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
        management_id: management_id(r)?,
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
        occurrences: occurrences(r),
    })
}

/// What cancels or re-registers a row. A foreign id from a row whose series data is
/// unreadable that is not an id at all falls back to the row's own.
pub(crate) fn management_id(r: &store::Reminder) -> Result<ReminderId, WorkbenchError> {
    ReminderId::new(r.management_id()).or_else(|_| id(&r.id))
}

fn occurrences(r: &store::Reminder) -> Option<wire::ReminderOccurrences> {
    let Some(store::ReminderSeries::Valid(series)) = &r.series else {
        return None;
    };
    let last = series.covered_end_index?;
    Some(wire::ReminderOccurrences {
        first_index: series.index,
        last_index: last,
        covered_count: last.checked_sub(series.index)?.checked_add(1)?,
        last_due_at: time(series.covered_last_due_ns?),
    })
}

pub(crate) fn zone_origin(origin: store::ZoneOrigin) -> wire::ReminderZoneOrigin {
    match origin {
        store::ZoneOrigin::Explicit => wire::ReminderZoneOrigin::Explicit,
        store::ZoneOrigin::Host => wire::ReminderZoneOrigin::Host,
        store::ZoneOrigin::UtcFallback => wire::ReminderZoneOrigin::UtcFallback,
    }
}

pub(crate) fn end(end: store::ReminderEnd) -> wire::ReminderEnd {
    match end {
        store::ReminderEnd::Count(count) => wire::ReminderEnd::Count { count },
        store::ReminderEnd::UntilNs(until) => wire::ReminderEnd::Until { until: time(until) },
    }
}

/// The normalized rule, its zone and its end, as a person reads them.
pub(crate) fn repeat(series: &store::SeriesRow) -> wire::ReminderRepeatView {
    let zone = series.schedule.zone();
    wire::ReminderRepeatView::Valid {
        rule: series.schedule.pattern().to_string(),
        timezone: zone.map(|zone| zone.name().to_owned()),
        zone_origin: zone.map(|zone| zone_origin(zone.origin)),
        end: end(series.schedule.end()),
        occurrence: series.index,
    }
}

pub(crate) fn view(
    r: &store::Reminder,
    held: Option<wire::ReminderHold>,
    current_project: &str,
) -> Result<wire::ReminderView, WorkbenchError> {
    let state = state(r.state);
    let same_project = current_project == r.project_id;
    let unreadable = matches!(r.series, Some(store::ReminderSeries::Invalid { .. }));
    Ok(wire::ReminderView {
        id: id(&r.id)?,
        management_id: management_id(r)?,
        body: if !same_project {
            // A move carries the failure reason, not text from the previous project.
            "[Previous project text hidden]".into()
        } else if unreadable {
            // A row whose recurrence does not read is shown as such, never copied.
            store::INVALID_REMINDER_DATA.into()
        } else {
            body(&r.body)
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
        repeat: match &r.series {
            Some(store::ReminderSeries::Valid(series)) if same_project => Some(repeat(series)),
            Some(store::ReminderSeries::Invalid { .. }) if same_project => {
                Some(wire::ReminderRepeatView::Invalid)
            }
            _ => None,
        },
    })
}

/// What a core host registers a weekday rule in when none is given.
pub(crate) fn default_zone(host: Option<&str>) -> wire::ReminderDefaultZone {
    let zone = store::ResolvedZone::host_default(host);
    wire::ReminderDefaultZone {
        name: zone.name().to_owned(),
        origin: zone_origin(zone.origin),
    }
}

/// The first row of a registration as a form's starting point. The original body keeps
/// the listing's masking.
pub(crate) fn template(
    template: &store::ReminderTemplate,
) -> Result<wire::ReminderTemplate, WorkbenchError> {
    let r = &template.first;
    let (timing, zone_origin) = match &r.series {
        Some(store::ReminderSeries::Valid(series)) => {
            let zone = series.schedule.zone();
            (
                wire::ReminderTiming::Repeat {
                    rule: series.schedule.pattern().to_string(),
                    timezone: zone.map(|zone| zone.name().to_owned()),
                    end: end(series.schedule.end()),
                },
                zone.map(|zone| self::zone_origin(zone.origin)),
            )
        }
        _ => (
            wire::ReminderTiming::Once {
                due_at: time(r.due_at_ns),
            },
            None,
        ),
    };
    Ok(wire::ReminderTemplate {
        id: management_id(r)?,
        active: template.active,
        creator: creator(&r.creator)?,
        body: body(&r.body),
        timing,
        zone_origin,
    })
}
