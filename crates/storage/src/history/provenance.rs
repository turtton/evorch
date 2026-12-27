//! What the initial prompt of a run with no parent was, from facts written before the prompt
//! and never changed: the run's hand-off thread or the seed of its lane. No prompt text is
//! matched and no other run's row is read: at most two rows, each by primary key.
use event_bus::{PresentedInput, PresentedInputKind};
use rusqlite::{Connection, OptionalExtension};

use crate::StorageError;

/// The columns of the run's own lane. A column that cannot be read as text is unknown.
struct Lane {
    thread: Option<String>,
    origin_thread: Option<String>,
    origin_run: Option<String>,
    start_seed: Option<String>,
}

#[derive(serde::Deserialize)]
struct Seed {
    run_id: String,
}

fn source(
    kind: PresentedInputKind,
    lane_id: Option<String>,
    sender_run_id: Option<String>,
    sender_thread_id: Option<String>,
) -> PresentedInput {
    PresentedInput {
        kind,
        topic: None,
        summary: None,
        sender_run_id,
        sender_thread_id,
        lane_id,
        item_id: None,
        truncated_from_bytes: None,
    }
}

/// `None` leaves the prompt the user's. A hand-off is decided before a lane seed, because a
/// hand-off also creates a lane.
pub(crate) fn initial_prompt(
    conn: &Connection,
    run: &str,
) -> Result<Option<PresentedInput>, StorageError> {
    let lane_id = format!("lane-{run}");
    let lane = conn
        .prepare_cached(
            "SELECT thread_id,origin_thread_id,origin_run_id,start_seed FROM lanes WHERE lane_id=?1",
        )?
        .query_row([&lane_id], |row| {
            Ok(Lane {
                thread: row.get(0).ok(),
                origin_thread: row.get(1).ok(),
                origin_run: row.get(2).ok(),
                start_seed: row.get(3).ok(),
            })
        })
        .optional()?;
    let escalation = event_bus::escalation_thread_id(run);
    if let Some(lane) = &lane
        && lane.thread.as_deref() == Some(escalation.as_str())
    {
        return Ok(Some(source(
            PresentedInputKind::Handoff,
            Some(lane_id),
            lane.origin_run.clone(),
            lane.origin_thread.clone(),
        )));
    }
    // A hand-off from before lanes has only its thread.
    let handed_over: Option<Option<String>> = conn
        .prepare_cached("SELECT escalation_source_run_id FROM threads WHERE thread_id=?1")?
        .query_row([&escalation], |row| Ok(row.get(0).ok()))
        .optional()?;
    if let Some(sender) = handed_over {
        return Ok(Some(source(
            PresentedInputKind::Handoff,
            None,
            sender,
            None,
        )));
    }
    let Some(lane) = lane else {
        return Ok(None);
    };
    let seeded = lane
        .start_seed
        .and_then(|seed| serde_json::from_str::<Seed>(&seed).ok());
    // An unreadable seed still belongs to this run's own lane.
    if seeded.is_some_and(|seed| seed.run_id != run) {
        return Ok(None);
    }
    Ok(Some(source(
        PresentedInputKind::LaneBrief,
        Some(lane_id),
        lane.origin_run,
        lane.origin_thread,
    )))
}
