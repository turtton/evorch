//! Public threads of a source and the subscriptions to them (ADR 0049 §3).
//!
//! A thread is announced once, by the transaction that records it: its row and its notice are
//! committed together, so no restart, rescan or archive state can announce it again. A
//! subscription is a wish stored here, never an operation on Discord; every change of it counts,
//! so a reference issued under an earlier subscription never opens again. The rows hold IDs,
//! states and positions only, and for a discovery notice the safe title and the creator's role
//! name the notice itself carries.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::discord_notices::{conflict, immediate, pending_count, scan_state};
use crate::StorageError;
use crate::discord_notice::*;
use crate::discord_role::DiscordRoleObservation;

/// The source the work belongs to, checked and brought up to `policy` the way a page of its
/// scan would: a stale connection or policy is refused, a newer policy retires what was judged
/// under the older one.
fn open_source(
    tx: &Transaction<'_>,
    channel: &str,
    destination: &str,
    generation: u64,
    policy: u64,
) -> Result<DiscordScanState, StorageError> {
    if !valid_id(channel) || destination.is_empty() || generation == 0 || policy == 0 {
        return Err(conflict("invalid_source"));
    }
    let retired_through: u64 = tx
        .query_row(
            "SELECT retired_through FROM discord_scan_state WHERE channel_id=?1",
            [channel],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    if generation <= retired_through {
        return Err(conflict("retired_source"));
    }
    let mut state = scan_state(tx, channel)?.ok_or_else(|| conflict("source_missing"))?;
    if state.generation != generation {
        return Err(conflict("stale_generation"));
    }
    if state.destination_thread_id != destination {
        return Err(conflict("destination_mismatch"));
    }
    if policy < state.policy {
        return Err(conflict("stale_policy"));
    }
    if policy > state.policy {
        tx.execute(
            "UPDATE discord_notices SET state='obsolete' WHERE channel_id=?1 AND state='pending' AND policy<?2",
            params![channel, policy],
        )?;
        tx.execute(
            "UPDATE discord_scan_state SET policy=?2 WHERE channel_id=?1",
            params![channel, policy],
        )?;
        state.policy = policy;
    }
    if !state.initialized || state.floor.is_none() {
        return Err(conflict("not_initialized"));
    }
    Ok(state)
}

/// Discovery begins under the current connection: the time before which no thread is a new one is
/// stored once. `true` when this call stored it; a later call leaves the stored time alone, so a
/// restart can never move it up past a thread created since.
pub(crate) fn begin_discovery(
    conn: &Connection,
    channel: &str,
    destination: &str,
    generation: u64,
    policy: u64,
    floor_ms: i64,
) -> Result<bool, StorageError> {
    let tx = immediate(conn)?;
    let state = open_source(&tx, channel, destination, generation, policy)?;
    let stored = state.thread_floor_ms.is_none();
    if stored {
        tx.execute(
            "UPDATE discord_scan_state SET thread_floor_ms=?2 WHERE channel_id=?1",
            params![channel, floor_ms],
        )?;
    }
    tx.commit()?;
    Ok(stored)
}

fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<(DiscordThreadRow, String)> {
    let state: String = r.get(2)?;
    Ok((
        DiscordThreadRow {
            thread_id: r.get(0)?,
            policy: r.get(1)?,
            state: DiscordThreadState::Gone,
            subscribed: r.get(3)?,
            subscription: r.get(4)?,
            cursor: r.get(5)?,
        },
        state,
    ))
}

fn thread_of(
    (mut row, state): (DiscordThreadRow, String),
) -> Result<DiscordThreadRow, StorageError> {
    row.state = DiscordThreadState::parse(&state)
        .ok_or_else(|| StorageError::Serialization("discord thread state".into()))?;
    Ok(row)
}

const ROW_COLUMNS: &str = "thread_id,policy,state,subscribed,subscription,cursor_message_id";

pub(crate) fn thread_row(
    conn: &Connection,
    channel: &str,
    generation: u64,
    thread: &str,
) -> Result<Option<DiscordThreadRow>, StorageError> {
    conn.query_row(
        &format!(
            "SELECT {ROW_COLUMNS} FROM discord_threads WHERE channel_id=?1 AND generation=?2 AND thread_id=?3"
        ),
        params![channel, generation, thread],
        row_of,
    )
    .optional()?
    .map(thread_of)
    .transpose()
}

/// The threads discovery must not judge again: every known one, and a quiet one judged under
/// `policy` or a newer one. A quiet thread judged under an older policy is judged again, because
/// the rule that made it quiet may have changed.
pub(crate) fn known_threads(
    conn: &Connection,
    channel: &str,
    generation: u64,
    policy: u64,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT thread_id FROM discord_threads WHERE channel_id=?1 AND generation=?2
           AND (state<>'quiet' OR policy>=?3)",
    )?;
    Ok(statement
        .query_map(params![channel, generation, policy], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// The subscribed threads of a source, oldest thread first.
pub(crate) fn subscribed_threads(
    conn: &Connection,
    channel: &str,
    generation: u64,
) -> Result<Vec<DiscordThreadRow>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ROW_COLUMNS} FROM discord_threads WHERE channel_id=?1 AND generation=?2 AND subscribed=1
         ORDER BY LENGTH(thread_id),thread_id"
    ))?;
    // A row that cannot be read is left out, not a reason to follow none of the others (DC-4).
    let rows: Vec<_> = statement
        .query_map(params![channel, generation], row_of)?
        .filter_map(Result::ok)
        .collect();
    Ok(rows
        .into_iter()
        .filter_map(|row| thread_of(row).ok())
        .collect())
}

fn insert_notice(
    tx: &Transaction<'_>,
    commit: &DiscordThreadsCommit,
    finding: &DiscordThreadFinding,
    notice: &DiscordThreadNotice,
) -> Result<usize, StorageError> {
    Ok(tx.execute(
        "INSERT OR IGNORE INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id,kind,thread_id,thread_title,creator_role,source_ref,thread_ref,author_id)
         VALUES (?1,?2,?3,?4,?5,'general',0,?6,'thread_discovered',?7,?8,?9,?10,?11,?12)",
        params![
            discord_thread_notification_id(&commit.channel_id, commit.generation, &finding.thread_id),
            commit.channel_id,
            commit.generation,
            commit.policy,
            thread_notice_key(&finding.thread_id),
            commit.destination_thread_id,
            finding.thread_id,
            notice.title,
            notice.creator_role,
            notice.source_ref,
            notice.thread_ref,
            finding.creator,
        ],
    )?)
}

/// New threads of one source with their discovery notices, in one transaction. A thread that
/// already has a row is not announced again (a quiet one is judged again only under a newer
/// policy than the one it was judged under). When the source already holds as many pending
/// notices as it may, an announcement is left unrecorded for a later tick instead of being lost.
pub(crate) fn commit_findings(
    conn: &Connection,
    commit: &DiscordThreadsCommit,
    observation: &DiscordRoleObservation,
) -> Result<DiscordThreadsOutcome, StorageError> {
    if commit.findings.iter().any(|f| !valid_id(&f.thread_id)) {
        return Err(conflict("invalid_thread"));
    }
    let tx = immediate(conn)?;
    let state = open_source(
        &tx,
        &commit.channel_id,
        &commit.destination_thread_id,
        commit.generation,
        commit.policy,
    )?;
    if state.thread_floor_ms.is_none() {
        return Err(conflict("discovery_not_begun"));
    }
    // What the lookups of this scan showed ends the periods of people who no longer hold the role,
    // before the threads are judged with them: the thread whose scan showed it is still inside the
    // period, the next one is not.
    super::discord_roles::observe_in(&tx, &commit.channel_id, observation)?;
    let mut outcome = DiscordThreadsOutcome::default();
    let mut pending = pending_count(&tx, &commit.channel_id)?;
    for finding in &commit.findings {
        let existing: Option<(String, u64, bool)> = tx
            .query_row(
                "SELECT state,policy,subscribed FROM discord_threads WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
                params![commit.channel_id, commit.generation, finding.thread_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let judged_again = match existing {
            None => false,
            Some((state, policy, false)) if state == "quiet" && policy < commit.policy => true,
            Some(_) => continue,
        };
        // A thread made, or started from a message, by someone whose role is being changed (or was
        // while it was made) is not announced: it is recorded as judged and left quiet. The time that
        // counts is the thread's own creation, which a thread started from an older message does not
        // share with its ID; one whose creation cannot be told is quiet if the person ever was.
        let mut quiet_origin = false;
        for person in [&finding.creator, &finding.starter].into_iter().flatten() {
            quiet_origin |= super::discord_roles::author_quiet_at(
                &tx,
                &commit.channel_id,
                person,
                finding.created_ms,
            )?;
        }
        let announced = finding.notice.as_ref().filter(|_| !quiet_origin);
        match announced {
            Some(notice) => {
                if pending >= DISCORD_MAX_PENDING {
                    outcome.deferred += 1;
                    continue;
                }
                if judged_again {
                    tx.execute(
                        "UPDATE discord_threads SET state='announced',policy=?4 WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
                        params![commit.channel_id, commit.generation, finding.thread_id, commit.policy],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO discord_threads(channel_id,thread_id,generation,policy,destination_thread_id,state)
                         VALUES (?1,?2,?3,?4,?5,'announced')",
                        params![
                            commit.channel_id,
                            finding.thread_id,
                            commit.generation,
                            commit.policy,
                            commit.destination_thread_id
                        ],
                    )?;
                }
                if insert_notice(&tx, commit, finding, notice)? > 0 {
                    pending += 1;
                    outcome.announced += 1;
                }
            }
            None => {
                if judged_again {
                    tx.execute(
                        "UPDATE discord_threads SET policy=?4 WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
                        params![commit.channel_id, commit.generation, finding.thread_id, commit.policy],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO discord_threads(channel_id,thread_id,generation,policy,destination_thread_id,state)
                         VALUES (?1,?2,?3,?4,?5,'quiet')",
                        params![
                            commit.channel_id,
                            finding.thread_id,
                            commit.generation,
                            commit.policy,
                            commit.destination_thread_id
                        ],
                    )?;
                }
                outcome.recorded_quiet += 1;
            }
        }
        // Who the thread comes from stays on its row: a role change for either of them holds back
        // what is pending of the thread, and the posts of anybody in it are judged against them.
        tx.execute(
            "UPDATE discord_threads SET creator_id=?4,starter_id=?5 WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
            params![
                commit.channel_id,
                commit.generation,
                finding.thread_id,
                finding.creator,
                finding.starter
            ],
        )?;
    }
    tx.commit()?;
    Ok(outcome)
}

/// Stop delivering a thread: what is pending for it is retired with the subscription.
/// Retire the pending notices of a thread: its messages, and with `discovery` also the one that
/// announced it. Ending a subscription keeps the announcement; a thread that may no longer be shown
/// keeps nothing.
fn retire_thread_notices(
    tx: &Transaction<'_>,
    channel: &str,
    thread: &str,
    discovery: bool,
) -> Result<(), StorageError> {
    tx.execute(
        "UPDATE discord_notices SET state='obsolete'
          WHERE channel_id=?1 AND thread_id=?2 AND state='pending' AND (kind='message' OR ?3)",
        params![channel, thread, discovery],
    )?;
    Ok(())
}

/// Store the wish to follow a thread, or to stop following it. Idempotent: a wish equal to what
/// is stored changes nothing, not even the position a subscription started at. Every change
/// counts, in both directions, so references of the earlier subscription are dead for good.
pub(crate) fn set_subscription(
    conn: &Connection,
    change: &DiscordSubscriptionChange,
) -> Result<DiscordSubscription, StorageError> {
    if !valid_id(&change.thread_id)
        || change
            .start
            .as_deref()
            .is_some_and(|start| !valid_id(start))
    {
        return Err(conflict("invalid_thread"));
    }
    let tx = immediate(conn)?;
    open_source(
        &tx,
        &change.channel_id,
        &change.destination_thread_id,
        change.generation,
        change.policy,
    )?;
    let row = thread_row(
        &tx,
        &change.channel_id,
        change.generation,
        &change.thread_id,
    )?;
    let result = match (row, change.subscribed) {
        (Some(row), false) if row.state == DiscordThreadState::Gone => DiscordSubscription {
            subscribed: false,
            subscription: row.subscription,
            changed: false,
        },
        (Some(row), true) if row.state == DiscordThreadState::Gone => {
            return Err(conflict("thread_gone"));
        }
        (Some(row), wish) if row.subscribed == wish => DiscordSubscription {
            subscribed: wish,
            subscription: row.subscription,
            changed: false,
        },
        (None, false) => DiscordSubscription {
            subscribed: false,
            subscription: 0,
            changed: false,
        },
        (row, true) => {
            let subscribed: usize = tx.query_row(
                "SELECT COUNT(*) FROM discord_threads WHERE channel_id=?1 AND generation=?2 AND subscribed=1",
                params![change.channel_id, change.generation],
                |r| r.get(0),
            )?;
            if subscribed >= DISCORD_MAX_SUBSCRIBED_THREADS {
                return Err(conflict("subscription_limit"));
            }
            let subscription = row.as_ref().map_or(1, |row| row.subscription + 1);
            if row.is_some() {
                tx.execute(
                    "UPDATE discord_threads SET subscribed=1,subscription=?4,cursor_message_id=?5,policy=?6,
                       state=CASE WHEN state='quiet' THEN 'known' ELSE state END
                      WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
                    params![
                        change.channel_id,
                        change.generation,
                        change.thread_id,
                        subscription,
                        change.start,
                        change.policy
                    ],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO discord_threads(channel_id,thread_id,generation,policy,destination_thread_id,state,subscribed,subscription,cursor_message_id)
                     VALUES (?1,?2,?3,?4,?5,'known',1,?6,?7)",
                    params![
                        change.channel_id,
                        change.thread_id,
                        change.generation,
                        change.policy,
                        change.destination_thread_id,
                        subscription,
                        change.start
                    ],
                )?;
            }
            DiscordSubscription {
                subscribed: true,
                subscription,
                changed: true,
            }
        }
        (Some(row), false) => {
            tx.execute(
                "UPDATE discord_threads SET subscribed=0,subscription=?4
                  WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
                params![
                    change.channel_id,
                    change.generation,
                    change.thread_id,
                    row.subscription + 1
                ],
            )?;
            retire_thread_notices(&tx, &change.channel_id, &change.thread_id, false)?;
            DiscordSubscription {
                subscribed: false,
                subscription: row.subscription + 1,
                changed: true,
            }
        }
    };
    tx.commit()?;
    Ok(result)
}

/// One page of a subscribed thread with the notices it yields, and the thread's cursor, in one
/// transaction. Refused when the subscription the page was read under is no longer the
/// current one.
pub(crate) fn commit_thread_page(
    conn: &Connection,
    page: &DiscordThreadPage,
    observation: &DiscordRoleObservation,
) -> Result<DiscordThreadPageOutcome, StorageError> {
    if !valid_id(&page.thread_id)
        || !valid_id(&page.cursor)
        || page
            .notices
            .iter()
            .any(|n| !valid_id(&n.message_id) || n.author.as_deref().is_some_and(|a| !valid_id(a)))
        || [&page.creator, &page.starter]
            .into_iter()
            .flatten()
            .any(|person| !valid_id(person))
    {
        return Err(conflict("invalid_thread"));
    }
    let tx = immediate(conn)?;
    open_source(
        &tx,
        &page.channel_id,
        &page.destination_thread_id,
        page.generation,
        page.policy,
    )?;
    super::discord_roles::observe_in(&tx, &page.channel_id, observation)?;
    let row = thread_row(&tx, &page.channel_id, page.generation, &page.thread_id)?
        .filter(|row| row.subscribed && row.subscription == page.subscription)
        .ok_or_else(|| conflict("subscription_changed"))?;
    if row
        .cursor
        .as_deref()
        .is_some_and(|stored| id_cmp(&page.cursor, stored).is_le())
    {
        return Err(conflict("cursor_regressed"));
    }
    let mut outcome = DiscordThreadPageOutcome::default();
    let mut pending = pending_count(&tx, &page.channel_id)?;
    for notice in &page.notices {
        let id = notice.message_id.as_str();
        if id_cmp(id, &page.cursor).is_gt()
            || row
                .cursor
                .as_deref()
                .is_some_and(|stored| id_cmp(id, stored).is_le())
        {
            return Err(conflict("message_outside_page"));
        }
        // Whoever wrote the message, and the people the thread comes from, are judged at the time of
        // the message: a post of somebody else in a thread of a person kept quiet is quiet as well,
        // however late it is scanned.
        let mut quiet = false;
        for person in notice
            .author
            .iter()
            .chain(page.creator.iter())
            .chain(page.starter.iter())
        {
            quiet |= super::discord_roles::author_quiet(&tx, &page.channel_id, person, id)?;
        }
        if quiet {
            outcome.held_back += 1;
            continue;
        }
        if pending >= DISCORD_MAX_PENDING {
            outcome.dropped += 1;
            continue;
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id,kind,thread_id,thread_ref,author_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'message',?9,?10,?11)",
            params![
                discord_notification_id(&page.channel_id, page.generation, id),
                page.channel_id,
                page.generation,
                page.policy,
                id,
                notice.standing.as_str(),
                notice.direct_mention,
                page.destination_thread_id,
                page.thread_id,
                page.thread_ref,
                notice.author,
            ],
        )?;
        if inserted > 0 {
            outcome.inserted += 1;
            pending += 1;
        }
    }
    if outcome.dropped > 0 || page.undecided {
        tx.execute(
            "UPDATE discord_scan_state SET sync_incomplete=1 WHERE channel_id=?1",
            [&page.channel_id],
        )?;
    }
    tx.execute(
        "UPDATE discord_threads SET cursor_message_id=?4,creator_id=COALESCE(?5,creator_id),starter_id=COALESCE(?6,starter_id)
          WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
        params![
            page.channel_id,
            page.generation,
            page.thread_id,
            page.cursor,
            page.creator,
            page.starter
        ],
    )?;
    tx.commit()?;
    Ok(outcome)
}

/// Record a re-judgement of a thread. A thread that is hidden or gone stops being delivered and
/// loses its subscription (which counts, so its references die).
pub(crate) fn settle_thread(
    conn: &Connection,
    channel: &str,
    generation: u64,
    policy: u64,
    thread: &str,
    settlement: DiscordThreadSettlement,
    subscription: Option<u64>,
) -> Result<(), StorageError> {
    let tx = immediate(conn)?;
    let Some(row) = thread_row(&tx, channel, generation, thread)? else {
        return Ok(());
    };
    if subscription.is_some_and(|expected| row.subscription != expected) {
        return Ok(());
    }
    match settlement {
        DiscordThreadSettlement::Visible => {
            if row.policy < policy && row.state != DiscordThreadState::Gone {
                tx.execute(
                    "UPDATE discord_threads SET policy=?4 WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
                    params![channel, generation, thread, policy],
                )?;
            }
        }
        DiscordThreadSettlement::Quiet => {
            retire_thread_notices(&tx, channel, thread, true)?;
        }
        DiscordThreadSettlement::Hidden | DiscordThreadSettlement::Gone => {
            let state = if settlement == DiscordThreadSettlement::Gone {
                "gone"
            } else {
                "quiet"
            };
            tx.execute(
                "UPDATE discord_threads SET state=?4,policy=MAX(policy,?5),subscribed=0,
                   subscription=subscription+?6 WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
                params![
                    channel,
                    generation,
                    thread,
                    state,
                    policy,
                    i64::from(row.subscribed)
                ],
            )?;
            retire_thread_notices(&tx, channel, thread, true)?;
        }
    }
    tx.commit()?;
    Ok(())
}
