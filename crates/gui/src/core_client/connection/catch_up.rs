//! Events the reader had already received, applied together.
//!
//! The reader keeps receiving while the actor waits (a command's reply, a page of history),
//! so several events can be queued by the time it reads the next one. They are applied under
//! one hold of the lock, in order, and published once: a frame sees the cut before the
//! first of them or after the last, never between two.
use super::*;
use crate::core_client::cache::RowPositions;
use workbench_protocol::events::ResyncReason;

/// What applying a run of events found.
pub(super) struct Applied {
    /// A goodbye of the core was among the events (this run or an earlier one).
    pub orderly: bool,
    /// Threads whose reminders changed, in order: their history is read once the run is
    /// published (not under the lock).
    pub reminders: Vec<ThreadId>,
    /// Threads whose published history was renumbered by a late delivery, in order: read
    /// again once the run is published, and shown as failed if that cannot be done.
    pub invalidated: Vec<ThreadId>,
    pub end: Option<End>,
}

/// How the run ended the session, when it did.
pub(super) enum End {
    /// The core ended the subscription with `ResyncRequired` on a connection that stands: not
    /// applied (the cut on screen stays as it was) and read again on this connection.
    Resync {
        ending: String,
        epoch: u64,
        reason: ResyncReason,
    },
    /// An event the cut cannot continue from. `ending` is the core's own notice when it was
    /// one. `resync` says whether the session is read again on this connection; a restart that
    /// was announced, a goodbye or a connection that is gone are not (the loss tells which).
    Stopped {
        ending: Option<(String, u64)>,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        resync: bool,
    },
}

/// Apply `events` in order to the state the caller holds. `orderly` is whether an earlier run
/// already carried the core's goodbye.
pub(super) fn apply(
    stands: impl Fn(&Shared) -> bool,
    state: &mut Shared,
    events: Vec<EventEnvelope>,
    mut orderly: bool,
    now: web_time::Instant,
) -> Applied {
    // A lone event searches the history as it always did: indexing it costs more than it saves.
    let mut rows = (events.len() > 1).then(RowPositions::default);
    let mut reminders = Vec::new();
    let mut invalidated = Vec::new();
    let mut events = events.into_iter();
    while let Some(event) = events.next() {
        orderly |= auto_reconnect::is_orderly_shutdown(&event.event);
        if let UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) = &event.event
            && stands(state)
        {
            state.begin_resync(now);
            return Applied {
                orderly,
                reminders: Vec::new(),
                invalidated: Vec::new(),
                end: Some(End::Resync {
                    ending: format!("{:?}", event.event),
                    epoch: event.cursor.core_epoch.get(),
                    reason: *reason,
                }),
            };
        }
        let ending = event
            .event
            .ends_subscription()
            .then(|| (format!("{:?}", event.event), event.cursor.core_epoch.get()));
        let reminder = match &event.event {
            UiEvent::Conversation(
                workbench_protocol::conversation::ConversationEvent::ReminderChanged {
                    thread, ..
                },
            ) => Some(thread.clone()),
            _ => None,
        };
        let late = match &event.event {
            UiEvent::Conversation(
                workbench_protocol::conversation::ConversationEvent::HistoryInvalidated { thread },
            ) => Some(thread.clone()),
            _ => None,
        };
        if state.deliver_event_with(event, rows.as_mut()) {
            if let Some(thread) = reminder
                && !reminders.contains(&thread)
            {
                reminders.push(thread);
            }
            if let Some(thread) = late
                && !invalidated.contains(&thread)
            {
                invalidated.push(thread);
            }
            continue;
        }
        let resync = !orderly && stands(state);
        if resync {
            state.begin_resync(now);
        } else {
            // Not read again: what was received behind it still belongs to the cut that is
            // on screen, as it did when each event was read on its own.
            for event in events.by_ref() {
                orderly |= auto_reconnect::is_orderly_shutdown(&event.event);
                let _ = state.deliver_event_with(event, rows.as_mut());
            }
        }
        return Applied {
            orderly,
            reminders: Vec::new(),
            invalidated: Vec::new(),
            end: Some(End::Stopped { ending, resync }),
        };
    }
    Applied {
        orderly,
        reminders,
        invalidated,
        end: None,
    }
}

/// Apply `events` in order whatever they are: for what was received before the connection
/// was found closed (the core's goodbye, the evidence of a restart), which the session
/// decides nothing from any more.
pub(super) fn apply_events(state: &mut Shared, events: Vec<EventEnvelope>) -> bool {
    let mut rows = (events.len() > 1).then(RowPositions::default);
    let mut orderly = false;
    for event in events {
        orderly |= auto_reconnect::is_orderly_shutdown(&event.event);
        let _ = state.deliver_event_with(event, rows.as_mut());
    }
    orderly
}
