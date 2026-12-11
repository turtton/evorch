use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::discord_candidate::*;
use crate::thread_index::{SnapshotReceipt, SnapshotWrite};
use crate::{HostInputProvenance, HostInputReceipt, HostInputStatus, StorageError};

fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

/// The route of an intake as stored. A row that cannot be read is an error, never "no lead" and
/// never a revision.
fn route_in(
    conn: &Connection,
    intake: &DiscordCandidateIntake,
) -> Result<Option<DiscordCandidateRoute>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT lead_thread,revision FROM discord_candidate_routes
             WHERE project_key=?1 AND service='discord' AND intake_thread=?2",
            params![intake.project_key, intake.intake_thread],
            |r| {
                Ok(DiscordCandidateRoute {
                    lead_thread: r.get(0)?,
                    revision: r.get(1)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn route(
    conn: &Connection,
    intake: &DiscordCandidateIntake,
) -> Result<Option<DiscordCandidateRoute>, StorageError> {
    intake.validate()?;
    route_in(conn, intake)
}

/// The intakes whose stored route names a lead: what the owner's configuration has to be compared
/// with so that a lead it no longer names is retired.
pub(crate) fn led_intakes(conn: &Connection) -> Result<Vec<DiscordCandidateIntake>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT project_key,intake_thread FROM discord_candidate_routes
         WHERE service='discord' AND lead_thread IS NOT NULL",
    )?;
    let rows = statement.query_map([], |r| {
        Ok(DiscordCandidateIntake {
            project_key: r.get(0)?,
            intake_thread: r.get(1)?,
        })
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// Retires what an intake proposed under an older route: it never reaches the lead, and the
/// message it stood for is free to be proposed again under the new one. A reserved room stays
/// spent: a change of lead gives nothing back.
fn retire_older(
    conn: &Connection,
    intake: &DiscordCandidateIntake,
    revision: u64,
) -> Result<usize, StorageError> {
    let retired = conn.execute(
        "UPDATE discord_candidates SET state='retired',reserved_core=NULL
         WHERE project_key=?1 AND service='discord' AND intake_thread=?2 AND state!='retired'
           AND NOT (typeof(route_revision)='integer' AND route_revision>=?3)",
        params![intake.project_key, intake.intake_thread, revision],
    )?;
    forget_retired_posts(conn)?;
    Ok(retired)
}

fn forget_retired_posts(conn: &Connection) -> Result<(), StorageError> {
    for table in ["discord_candidate_posts", "discord_candidate_sources"] {
        conn.execute(
            &format!(
                "DELETE FROM {table} WHERE candidate_id IN
                   (SELECT candidate_id FROM discord_candidates WHERE state='retired')"
            ),
            [],
        )?;
    }
    Ok(())
}

/// The owner's choice of lead for an intake. A different lead (or none) is a new revision and
/// retires the candidates of the older ones; the same lead changes nothing. A row that cannot be
/// read is replaced by a revision beyond every one a candidate carries.
pub(crate) fn set_route(
    conn: &Connection,
    intake: &DiscordCandidateIntake,
    lead_thread: Option<&str>,
) -> Result<DiscordCandidateRoute, StorageError> {
    intake.validate()?;
    if lead_thread.is_some_and(|lead| !valid_key(lead)) {
        return Err(StorageError::Serialization(
            "discord candidate: a lead thread is not a thread".into(),
        ));
    }
    let tx = immediate(conn)?;
    let wanted = lead_thread.map(str::to_owned);
    let stored = route_in(&tx, intake);
    let (revision, changed) = match &stored {
        Ok(Some(route)) if route.lead_thread == wanted => (route.revision, false),
        Ok(Some(route)) => (route.revision.saturating_add(1), true),
        Ok(None) => (1, true),
        Err(_) => {
            let beyond: u64 = tx.query_row(
                "SELECT COALESCE(MAX(CASE WHEN typeof(route_revision)='integer' THEN route_revision END),0)
                 FROM discord_candidates WHERE project_key=?1 AND service='discord' AND intake_thread=?2",
                params![intake.project_key, intake.intake_thread],
                |r| r.get(0),
            )?;
            (beyond.saturating_add(1), true)
        }
    };
    if changed {
        tx.execute(
            "INSERT INTO discord_candidate_routes(project_key,service,intake_thread,lead_thread,revision)
             VALUES (?1,'discord',?2,?3,?4)
             ON CONFLICT(project_key,service,intake_thread) DO UPDATE SET lead_thread=?3,revision=?4",
            params![intake.project_key, intake.intake_thread, wanted, revision],
        )?;
        retire_older(&tx, intake, revision)?;
    }
    tx.commit()?;
    Ok(DiscordCandidateRoute {
        lead_thread: wanted,
        revision,
    })
}

/// Whether the author of the message, or the creator or the starter of its thread, is held quiet by a
/// role change for them, at the time of the message (ADR 0049 §4). A person the ledger cannot
/// answer for is quiet.
fn quiet(conn: &Connection, post: &DiscordCandidatePost) -> Result<bool, StorageError> {
    let mut people = vec![post.author_id.clone()];
    if let Some(thread) = &post.thread_id {
        let origins: Option<(Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT creator_id,starter_id FROM discord_threads WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
                params![post.channel_id, post.generation, thread],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((creator, starter)) = origins {
            people.extend(creator);
            people.extend(starter);
        }
    }
    for person in &people {
        if super::discord_roles::author_quiet(conn, &post.channel_id, person, &post.message_id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the scope a candidate was proposed under still is the stored one, as far as the ledgers
/// of the connection can tell (no Discord, so it may run inside a writer transaction): no newer
/// connection generation or policy version of its channel has been committed, the source was not taken
/// out of the configuration at or after the generation, and a message of a
/// thread still has the subscription it was proposed under. The host knows more than the ledger, so
/// an older stored version is not against it; whatever the ledger shows to have moved on is.
fn scope_current(conn: &Connection, post: &DiscordCandidatePost) -> Result<bool, StorageError> {
    let state: Option<(i64, i64, i64)> = conn
        .query_row(
            "SELECT generation,policy,retired_through FROM discord_scan_state WHERE channel_id=?1",
            [&post.channel_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((generation, policy, retired_through)) = state {
        let (post_generation, post_policy) = (
            i64::try_from(post.generation).unwrap_or(i64::MAX),
            i64::try_from(post.policy).unwrap_or(i64::MAX),
        );
        // A source taken out of the configuration keeps its generation and policy and only moves
        // `retired_through`: nothing of a generation up to it is shown again, however old the
        // reservation. A channel the ledger has no row for, or knows only an older version of,
        // is not against the post: the host knows more.
        if post_generation <= retired_through
            || generation > post_generation
            || (generation == post_generation && policy > post_policy)
        {
            return Ok(false);
        }
    }
    let Some(thread) = &post.thread_id else {
        return Ok(true);
    };
    let row: Option<(i64, bool, i64)> = conn
        .query_row(
            "SELECT generation,subscribed,subscription FROM discord_threads WHERE channel_id=?1 AND thread_id=?2",
            params![post.channel_id, thread],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? == 1, r.get(2)?)),
        )
        .optional()?;
    Ok(row.is_some_and(|(generation, subscribed, subscription)| {
        subscribed
            && u64::try_from(generation).is_ok_and(|g| g == post.generation)
            && u64::try_from(subscription).is_ok_and(|s| s == post.subscription)
    }))
}

fn pending_count(conn: &Connection, project: &str) -> Result<usize, StorageError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM discord_candidates WHERE project_key=?1 AND state IN ('queued','reserved')
           AND intake_thread NOT IN (SELECT thread_id FROM thread_tombstones)",
        [project],
        |r| r.get::<_, usize>(0),
    )?)
}

/// How a proposal stands to the scope an existing candidate was proposed under.
enum ProposedScope {
    Same,
    Newer,
    /// Older, or not comparable: nothing shows it to be newer.
    Stale,
}

/// Generation and policy version only grow, and a new generation starts the subscription version
/// again, so within one generation the pair (policy, subscription) is partly ordered and across
/// generations only the policy version tells. A proposal is newer only when that is certain.
fn scope_of_proposal(old: (u64, u64, u64), new: &DiscordCandidatePost) -> ProposedScope {
    let (generation, policy, subscription) = old;
    let now = (new.generation, new.policy, new.subscription);
    if now == old {
        ProposedScope::Same
    } else if (now.0 > generation && now.1 > policy)
        || (now.0 == generation && now.1 >= policy && now.2 >= subscription)
    {
        ProposedScope::Newer
    } else {
        ProposedScope::Stale
    }
}

pub(crate) fn enqueue(
    conn: &Connection,
    proposal: &DiscordCandidateProposal,
    now_ms: i64,
) -> Result<DiscordCandidateEnqueue, StorageError> {
    proposal.validate()?;
    let tx = immediate(conn)?;
    let intake = &proposal.intake;
    let Ok(Some(DiscordCandidateRoute {
        lead_thread: Some(lead),
        revision,
    })) = route_in(&tx, intake)
    else {
        return Ok(DiscordCandidateEnqueue::Unavailable);
    };
    let gone: bool = tx.query_row(
        "SELECT ?1 IN (SELECT thread_id FROM thread_tombstones)",
        [&intake.intake_thread],
        |r| r.get(0),
    )?;
    if gone || quiet(&tx, &proposal.post)? {
        return Ok(DiscordCandidateEnqueue::Unavailable);
    }
    let post = &proposal.post;
    let thread = post.thread_id.clone().unwrap_or_default();
    let existing: Option<(String, u64, u64, u64)> = tx
        .query_row(
            "SELECT candidate_id,generation,policy,subscription FROM discord_candidate_posts
             WHERE intake_thread=?1 AND guild_id=?2 AND channel_id=?3 AND thread_id=?4 AND message_id=?5",
            params![
                intake.intake_thread,
                post.guild_id,
                post.channel_id,
                thread,
                post.message_id
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    if let Some((candidate_id, generation, policy, subscription)) = existing {
        let delivered: bool = tx.query_row(
            "SELECT state='delivered' FROM discord_candidates WHERE candidate_id=?1",
            [&candidate_id],
            |r| r.get(0),
        )?;
        // The row is changed only by a proposal that is certainly newer than it: a late one, or one
        // that cannot be put before or after it, changes nothing and names nothing. A proposal of the
        // same scope gets the candidate back. A newer one replaces a waiting candidate (an older one
        // would be shown to nobody) in this transaction; a candidate a lead took stays the message's.
        match scope_of_proposal((generation, policy, subscription), post) {
            ProposedScope::Stale => return Ok(DiscordCandidateEnqueue::Unavailable),
            ProposedScope::Same => return Ok(DiscordCandidateEnqueue::Queued { candidate_id }),
            ProposedScope::Newer if delivered => {
                return Ok(DiscordCandidateEnqueue::Queued { candidate_id });
            }
            ProposedScope::Newer => {}
        }
        tx.execute(
            "UPDATE discord_candidates SET state='retired',reserved_core=NULL WHERE candidate_id=?1",
            [&candidate_id],
        )?;
        forget_retired_posts(&tx)?;
    }
    if pending_count(&tx, &intake.project_key)? >= DISCORD_CANDIDATE_PENDING_LIMIT {
        return Ok(DiscordCandidateEnqueue::Paused);
    }
    tx.execute(
        "INSERT INTO discord_candidates(candidate_id,project_key,service,intake_thread,intake_run_id,route_revision,lead_thread,enqueued_at)
         VALUES (?1,?2,'discord',?3,?4,?5,?6,?7)",
        params![
            proposal.candidate_id,
            intake.project_key,
            intake.intake_thread,
            proposal.intake_run_id,
            revision,
            lead,
            now_ms
        ],
    )?;
    tx.execute(
        "INSERT INTO discord_candidate_posts(candidate_id,intake_thread,guild_id,channel_id,thread_id,message_id,author_id,generation,policy,subscription)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            proposal.candidate_id,
            intake.intake_thread,
            post.guild_id,
            post.channel_id,
            thread,
            post.message_id,
            post.author_id,
            post.generation,
            post.policy,
            post.subscription
        ],
    )?;
    let source = &proposal.source;
    tx.execute(
        "INSERT INTO discord_candidate_sources(candidate_id,call_id,result_ordinal,result_block,element,match_ref)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            proposal.candidate_id,
            source.call_id,
            source.result_ordinal,
            source.result_block,
            source.element,
            source.match_ref
        ],
    )?;
    tx.commit()?;
    Ok(DiscordCandidateEnqueue::Queued {
        candidate_id: proposal.candidate_id.clone(),
    })
}

/// The message a live candidate stands for. A retired candidate has none, and a row that cannot be
/// read is an error.
pub(crate) fn post(
    conn: &Connection,
    candidate_id: &str,
) -> Result<Option<DiscordCandidatePost>, StorageError> {
    if !valid_candidate_id(candidate_id) {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT guild_id,channel_id,thread_id,message_id,author_id,generation,policy,subscription
             FROM discord_candidate_posts WHERE candidate_id=?1",
            [candidate_id],
            |r| {
                let thread: String = r.get(2)?;
                Ok(DiscordCandidatePost {
                    guild_id: r.get(0)?,
                    channel_id: r.get(1)?,
                    thread_id: (!thread.is_empty()).then_some(thread),
                    message_id: r.get(3)?,
                    author_id: r.get(4)?,
                    generation: r.get(5)?,
                    policy: r.get(6)?,
                    subscription: r.get(7)?,
                })
            },
        )
        .optional()?)
}

fn budget_in(conn: &Connection, project: &str) -> Result<DiscordCandidateBudget, StorageError> {
    Ok(conn
        .query_row(
            "SELECT epoch,presented FROM discord_candidate_budget WHERE project_key=?1",
            [project],
            |r| {
                Ok(DiscordCandidateBudget {
                    epoch: r.get(0)?,
                    presented: r.get(1)?,
                })
            },
        )
        .optional()?
        .unwrap_or(DiscordCandidateBudget {
            epoch: 1,
            presented: 0,
        }))
}

pub(crate) fn budget(
    conn: &Connection,
    project: &str,
) -> Result<DiscordCandidateBudget, StorageError> {
    budget_in(conn, project)
}

/// The owner acted on a lead of the project: the unattended count starts again and what was held
/// until now may be offered. Only a lead some route of the project names counts. A count that
/// cannot be read is replaced.
pub(crate) fn note_intervention(
    conn: &Connection,
    project: &str,
    lead_thread: &str,
) -> Result<bool, StorageError> {
    if !valid_key(project) || !valid_key(lead_thread) {
        return Ok(false);
    }
    let tx = immediate(conn)?;
    let named: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_candidate_routes WHERE project_key=?1 AND lead_thread=?2)",
        params![project, lead_thread],
        |r| r.get(0),
    )?;
    if !named {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO discord_candidate_budget(project_key,epoch,presented) VALUES (?1,2,0)
         ON CONFLICT(project_key) DO UPDATE SET
           epoch=CASE WHEN typeof(epoch)='integer' THEN epoch+1 ELSE 2 END,presented=0",
        [project],
    )?;
    tx.commit()?;
    Ok(true)
}

/// What a queued row says, as far as it could be read.
struct Queued {
    rowid: i64,
    candidate_id: String,
    intake: DiscordCandidateIntake,
    intake_run_id: String,
    route_revision: u64,
    held_epoch: Option<u64>,
}

fn read_queued(r: &rusqlite::Row<'_>) -> rusqlite::Result<Queued> {
    Ok(Queued {
        rowid: r.get(0)?,
        candidate_id: r.get(1)?,
        intake: DiscordCandidateIntake {
            project_key: r.get(2)?,
            intake_thread: r.get(3)?,
        },
        intake_run_id: r.get(4)?,
        route_revision: r.get(5)?,
        held_epoch: r.get(6)?,
    })
}

/// The oldest candidate of a lead that may be shown now, and its room taken, in one transaction.
/// A candidate whose lead was changed or whose author is held quiet is retired on the way (it is
/// never offered late); one that cannot be read is retired and counted, and the next one is looked
/// at. A candidate held since a reservation ended in the dark waits for the owner.
pub(crate) fn reserve(
    conn: &Connection,
    claim: &DiscordCandidateClaim,
) -> Result<DiscordCandidateReservation, StorageError> {
    claim.validate()?;
    let tx = immediate(conn)?;
    let budget = budget_in(&tx, &claim.project_key);
    let (mut retire, mut quarantine) = (Vec::new(), Vec::new());
    let mut chosen: Option<Queued> = None;
    {
        let mut statement = tx.prepare(
            "SELECT rowid,candidate_id,project_key,intake_thread,intake_run_id,route_revision,held_epoch
             FROM discord_candidates
             WHERE project_key=?1 AND lead_thread=?2 AND state='queued'
               AND intake_thread NOT IN (SELECT thread_id FROM thread_tombstones) ORDER BY seq",
        )?;
        let mut rows = statement.query(params![claim.project_key, claim.lead_thread])?;
        while let Some(row) = rows.next()? {
            let rowid: i64 = row.get(0)?;
            let Ok(queued) = read_queued(row) else {
                quarantine.push(rowid);
                continue;
            };
            let Ok(Some(posted)) = post(&tx, &queued.candidate_id) else {
                quarantine.push(rowid);
                continue;
            };
            let current = match route_in(&tx, &queued.intake) {
                Ok(Some(route)) => {
                    route.revision == queued.route_revision
                        && route.lead_thread.as_deref() == Some(claim.lead_thread.as_str())
                }
                Ok(None) | Err(_) => false,
            };
            if !current {
                retire.push(queued.rowid);
                continue;
            }
            match quiet(&tx, &posted) {
                Ok(false) => {}
                Ok(true) => {
                    retire.push(queued.rowid);
                    continue;
                }
                Err(_) => {
                    quarantine.push(rowid);
                    continue;
                }
            }
            match scope_current(&tx, &posted) {
                Ok(true) => {}
                Ok(false) => {
                    retire.push(queued.rowid);
                    continue;
                }
                Err(_) => {
                    quarantine.push(rowid);
                    continue;
                }
            }
            let held = match (&budget, queued.held_epoch) {
                (Ok(budget), Some(epoch)) => epoch >= budget.epoch,
                _ => false,
            };
            if chosen.is_none() && !held {
                chosen = Some(queued);
            }
        }
    }
    let (retired, quarantined) = (retire.len(), quarantine.len());
    for rowid in retire.iter().chain(&quarantine) {
        tx.execute(
            "UPDATE discord_candidates SET state='retired',reserved_core=NULL WHERE rowid=?1",
            [rowid],
        )?;
    }
    forget_retired_posts(&tx)?;
    let result = match (chosen, &budget) {
        (None, _) => DiscordCandidateReserve::NothingQueued,
        (Some(_), Err(_)) => DiscordCandidateReserve::UnattendedLimit,
        (Some(_), Ok(budget)) if budget.presented >= DISCORD_CANDIDATE_UNATTENDED_LIMIT => {
            DiscordCandidateReserve::UnattendedLimit
        }
        (Some(queued), Ok(budget)) => {
            tx.execute(
                "UPDATE discord_candidates SET state='reserved',reserved_epoch=?2,reserved_core=?3,held_epoch=NULL WHERE rowid=?1",
                params![queued.rowid, budget.epoch, claim.core_epoch],
            )?;
            tx.execute(
                "INSERT INTO discord_candidate_budget(project_key,epoch,presented) VALUES (?1,?2,1)
                 ON CONFLICT(project_key) DO UPDATE SET presented=presented+1",
                params![claim.project_key, budget.epoch],
            )?;
            DiscordCandidateReserve::Reserved(DiscordReservedCandidate {
                candidate_id: queued.candidate_id,
                intake_thread: queued.intake.intake_thread,
                intake_run_id: queued.intake_run_id,
                route_revision: queued.route_revision,
                epoch: budget.epoch,
            })
        }
    };
    tx.commit()?;
    Ok(DiscordCandidateReservation {
        result,
        retired,
        quarantined,
    })
}

struct Stored {
    project_key: String,
    intake: DiscordCandidateIntake,
    intake_run_id: String,
    route_revision: u64,
    lead_thread: String,
    state: DiscordCandidateState,
    reserved_epoch: Option<u64>,
    reserved_core: Option<String>,
    outcome: Option<String>,
}

fn stored(conn: &Connection, candidate_id: &str) -> Result<Option<Stored>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT project_key,intake_thread,intake_run_id,route_revision,lead_thread,state,reserved_epoch,reserved_core,outcome
             FROM discord_candidates WHERE candidate_id=?1",
            [candidate_id],
            |r| {
                let state: String = r.get(5)?;
                let project_key: String = r.get(0)?;
                Ok(Stored {
                    intake: DiscordCandidateIntake {
                        project_key: project_key.clone(),
                        intake_thread: r.get(1)?,
                    },
                    project_key,
                    intake_run_id: r.get(2)?,
                    route_revision: r.get(3)?,
                    lead_thread: r.get(4)?,
                    state: DiscordCandidateState::parse(&state).ok_or_else(|| {
                        rusqlite::Error::InvalidColumnType(
                            5,
                            "state".into(),
                            rusqlite::types::Type::Text,
                        )
                    })?,
                    reserved_epoch: r.get(6)?,
                    reserved_core: r.get(7)?,
                    outcome: r.get(8)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn candidate(
    conn: &Connection,
    candidate_id: &str,
) -> Result<Option<DiscordCandidateRow>, StorageError> {
    let Some(row) = stored(conn, candidate_id)? else {
        return Ok(None);
    };
    let outcome = match row.outcome.as_deref() {
        None => None,
        Some(word) => Some(DiscordCandidateOutcome::parse(word).ok_or_else(|| {
            StorageError::Serialization("discord candidate: an outcome is not one".into())
        })?),
    };
    Ok(Some(DiscordCandidateRow {
        candidate_id: candidate_id.to_owned(),
        project_key: row.project_key,
        intake_thread: row.intake.intake_thread,
        intake_run_id: row.intake_run_id,
        route_revision: row.route_revision,
        lead_thread: row.lead_thread,
        state: row.state,
        outcome,
    }))
}

/// Whether the route of the candidate's intake still is the one it was proposed under.
fn route_is_current(conn: &Connection, row: &Stored) -> bool {
    matches!(
        route_in(conn, &row.intake),
        Ok(Some(route)) if route.revision == row.route_revision
            && route.lead_thread.as_deref() == Some(row.lead_thread.as_str())
    )
}

/// The receipt of a candidate: the lead run that took it, if it did.
fn receipt_of(
    conn: &Connection,
    candidate_id: &str,
) -> Result<Option<(String, String)>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT lead_thread,lead_run_id FROM discord_candidate_receipts WHERE candidate_id=?1",
            [candidate_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The room a reserved candidate holds is given back (its epoch still is the current one).
fn give_back_room(conn: &Connection, row: &Stored) -> Result<(), StorageError> {
    if let (Ok(budget), Some(epoch)) = (budget_in(conn, &row.project_key), row.reserved_epoch)
        && budget.epoch == epoch
    {
        conn.execute(
            "UPDATE discord_candidate_budget SET presented=MAX(presented-1,0) WHERE project_key=?1",
            [&row.project_key],
        )?;
    }
    Ok(())
}

/// A reservation made under an earlier intervention epoch of the project is made again under the
/// current one before the candidate is shown: the room it took was reset with the epoch, so showing
/// it would be one that no count holds. `false` when the current epoch has no room left.
fn rebase_epoch(conn: &Connection, candidate_id: &str, row: &Stored) -> Result<bool, StorageError> {
    let budget = budget_in(conn, &row.project_key)?;
    if row.reserved_epoch == Some(budget.epoch) {
        return Ok(true);
    }
    if budget.presented >= DISCORD_CANDIDATE_UNATTENDED_LIMIT {
        return Ok(false);
    }
    conn.execute(
        "UPDATE discord_candidates SET reserved_epoch=?2 WHERE candidate_id=?1",
        params![candidate_id, budget.epoch],
    )?;
    conn.execute(
        "INSERT INTO discord_candidate_budget(project_key,epoch,presented) VALUES (?1,?2,1)
         ON CONFLICT(project_key) DO UPDATE SET presented=presented+1",
        params![row.project_key, budget.epoch],
    )?;
    Ok(true)
}

/// The lead run took the reserved candidate into its history: the receipt and the delivered state
/// commit together, in the caller's transaction when it has one to join. A replay after a lost
/// acknowledgement finds the receipt and adds nothing.
pub(crate) fn commit_delivery_in(
    conn: &Connection,
    candidate_id: &str,
    lead_run_id: &str,
    core_epoch: &str,
    now_ms: i64,
) -> Result<DiscordCandidateDelivery, StorageError> {
    if !valid_candidate_id(candidate_id) || !valid_key(lead_run_id) || !valid_key(core_epoch) {
        return Ok(DiscordCandidateDelivery::Refused);
    }
    let Ok(Some(row)) = stored(conn, candidate_id) else {
        return Ok(DiscordCandidateDelivery::Refused);
    };
    match row.state {
        DiscordCandidateState::Delivered => {
            let same = receipt_of(conn, candidate_id)?
                .is_some_and(|(thread, run)| thread == row.lead_thread && run == lead_run_id);
            return Ok(if same {
                DiscordCandidateDelivery::AlreadyDelivered
            } else {
                DiscordCandidateDelivery::Refused
            });
        }
        DiscordCandidateState::Reserved if row.reserved_core.as_deref() == Some(core_epoch) => {}
        _ => return Ok(DiscordCandidateDelivery::Refused),
    }
    if !route_is_current(conn, &row) {
        return Ok(DiscordCandidateDelivery::Refused);
    }
    conn.execute(
        "INSERT INTO discord_candidate_receipts(candidate_id,lead_thread,lead_run_id,received_at) VALUES (?1,?2,?3,?4)",
        params![candidate_id, row.lead_thread, lead_run_id, now_ms],
    )?;
    conn.execute(
        "UPDATE discord_candidates SET state='delivered',reserved_core=NULL WHERE candidate_id=?1",
        [candidate_id],
    )?;
    Ok(DiscordCandidateDelivery::Committed)
}

pub(crate) fn commit_delivery(
    conn: &Connection,
    candidate_id: &str,
    lead_run_id: &str,
    core_epoch: &str,
    now_ms: i64,
) -> Result<DiscordCandidateDelivery, StorageError> {
    let tx = immediate(conn)?;
    if let Some(row) = stored(&tx, candidate_id).ok().flatten() {
        match admit(&tx, candidate_id, &row, core_epoch)? {
            Admit::Go => {}
            Admit::Refused(_) => return Ok(DiscordCandidateDelivery::Refused),
            Admit::Retired(_) => {
                tx.commit()?;
                return Ok(DiscordCandidateDelivery::Refused);
            }
        }
    }
    let result = commit_delivery_in(&tx, candidate_id, lead_run_id, core_epoch, now_ms)?;
    tx.commit()?;
    Ok(result)
}

/// A reserved room given back: the candidate waits again. With `hold` it is not offered before the
/// owner next acts on a lead (a reservation that ended in the dark may or may not have woken the
/// lead, and the lead is not woken twice for it). Without, it is offered at once.
fn release_in(
    conn: &Connection,
    candidate_id: &str,
    only_core: Option<&str>,
    hold: bool,
) -> Result<bool, StorageError> {
    let Some(row) = stored(conn, candidate_id).ok().flatten() else {
        return Ok(false);
    };
    if row.state != DiscordCandidateState::Reserved
        || only_core.is_some_and(|core| row.reserved_core.as_deref() != Some(core))
    {
        return Ok(false);
    }
    let budget = budget_in(conn, &row.project_key).ok();
    let held = if hold {
        row.reserved_epoch.or(budget.map(|b| b.epoch))
    } else {
        None
    };
    conn.execute(
        "UPDATE discord_candidates SET state='queued',reserved_core=NULL,reserved_epoch=NULL,held_epoch=?2 WHERE candidate_id=?1",
        params![candidate_id, held],
    )?;
    if let (Some(budget), Some(epoch)) = (budget, row.reserved_epoch)
        && budget.epoch == epoch
    {
        conn.execute(
            "UPDATE discord_candidate_budget SET presented=MAX(presented-1,0) WHERE project_key=?1",
            [&row.project_key],
        )?;
    }
    Ok(true)
}

pub(crate) fn release(
    conn: &Connection,
    candidate_id: &str,
    core_epoch: &str,
    hold: bool,
) -> Result<bool, StorageError> {
    let tx = immediate(conn)?;
    let released = release_in(&tx, candidate_id, Some(core_epoch), hold)?;
    tx.commit()?;
    Ok(released)
}

/// Reservations another core left behind ended in the dark: the room is given back and the
/// candidates wait for the owner. Returns how many.
pub(crate) fn settle_orphans(conn: &Connection, core_epoch: &str) -> Result<usize, StorageError> {
    let tx = immediate(conn)?;
    let ids: Vec<String> = {
        let mut statement = tx.prepare(
            "SELECT candidate_id FROM discord_candidates WHERE state='reserved' AND reserved_core IS NOT ?1",
        )?;
        statement
            .query_map([core_epoch], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect()
    };
    let mut settled = 0;
    for id in &ids {
        settled += usize::from(release_in(&tx, id, None, true)?);
    }
    tx.commit()?;
    Ok(settled)
}

/// What a lead says of a candidate it took. The caller has to be the lead run that holds the
/// receipt, for the lead the route still names, in the project the candidate belongs to, naming the
/// intake run that proposed it. The state and the outcome row commit together: the answer is
/// `Recorded` exactly when they did, whatever the intake is doing.
pub(crate) fn record_outcome(
    conn: &Connection,
    record: &DiscordOutcomeRecord,
    now_ms: i64,
) -> Result<DiscordOutcomeRecorded, StorageError> {
    record.validate()?;
    if !valid_candidate_id(&record.candidate_id) {
        return Ok(DiscordOutcomeRecorded::Refused);
    }
    let tx = immediate(conn)?;
    let Ok(Some(row)) = stored(&tx, &record.candidate_id) else {
        return Ok(DiscordOutcomeRecorded::Refused);
    };
    let held = matches!(
        receipt_of(&tx, &record.candidate_id),
        Ok(Some((thread, run))) if thread == row.lead_thread && run == record.lead_run_id
    );
    if row.state != DiscordCandidateState::Delivered
        || !held
        || row.project_key != record.project_key
        || row.lead_thread != record.lead_thread
        || row.intake_run_id != record.intake_run_id
        || !route_is_current(&tx, &row)
    {
        return Ok(DiscordOutcomeRecorded::Refused);
    }
    let previous = match row.outcome.as_deref() {
        None => None,
        Some(word) => match DiscordCandidateOutcome::parse(word) {
            Some(outcome) => Some(outcome),
            None => return Ok(DiscordOutcomeRecorded::Refused),
        },
    };
    let new = record.outcome;
    match previous {
        Some(previous) if previous == new => return Ok(DiscordOutcomeRecorded::Recorded),
        Some(DiscordCandidateOutcome::Accepted) | None => {}
        Some(_) => return Ok(DiscordOutcomeRecorded::Conflict),
    }
    tx.execute(
        "UPDATE discord_candidates SET outcome=?2 WHERE candidate_id=?1",
        params![record.candidate_id, new.as_str()],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO discord_candidate_outcomes(candidate_id,outcome,recorded_at) VALUES (?1,?2,?3)",
        params![record.candidate_id, new.as_str(), now_ms],
    )?;
    tx.commit()?;
    Ok(DiscordOutcomeRecorded::Recorded)
}

/// What the lead recorded and the intake has not taken, oldest first, for a candidate that still is
/// of its lead's route. A candidate whose author is held quiet is retired (what was recorded is not
/// shown late), and so is a row that cannot be read; the rest goes on.
pub(crate) fn pending_outcomes(
    conn: &Connection,
    intake_thread: &str,
    limit: usize,
) -> Result<DiscordPendingOutcomes, StorageError> {
    pending_outcomes_of(conn, intake_thread, None, limit)
}

/// [`pending_outcomes`] for the candidates one intake run proposed: what another run of the same
/// thread proposed is left where it is and does not take the place of these.
pub(crate) fn pending_outcomes_of(
    conn: &Connection,
    intake_thread: &str,
    intake_run_id: Option<&str>,
    limit: usize,
) -> Result<DiscordPendingOutcomes, StorageError> {
    if !valid_key(intake_thread) {
        return Ok(DiscordPendingOutcomes::default());
    }
    let tx = immediate(conn)?;
    let mut found = DiscordPendingOutcomes::default();
    let mut retire: Vec<String> = Vec::new();
    {
        let mut statement = tx.prepare(
            "SELECT c.candidate_id,o.outcome,o.recorded_at
             FROM discord_candidate_outcomes o JOIN discord_candidates c ON c.candidate_id=o.candidate_id
             WHERE c.intake_thread=?1 AND c.state='delivered' AND o.delivered_at IS NULL
               AND ?1 NOT IN (SELECT thread_id FROM thread_tombstones)
             ORDER BY o.rowid",
        )?;
        let mut rows = statement.query([intake_thread])?;
        while let Some(row) = rows.next()? {
            let decoded: rusqlite::Result<(String, String, i64)> =
                (|| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))();
            let Ok((candidate_id, word, recorded_at)) = decoded else {
                // The candidate id itself could not be read: nothing to retire by, and the row
                // is skipped. It cannot be shown.
                found.retired += 1;
                continue;
            };
            let Some(outcome) = DiscordCandidateOutcome::parse(&word) else {
                retire.push(candidate_id);
                continue;
            };
            let Ok(Some(row)) = stored(&tx, &candidate_id) else {
                retire.push(candidate_id);
                continue;
            };
            if intake_run_id.is_some_and(|run| row.intake_run_id != run) {
                continue;
            }
            if !route_is_current(&tx, &row) {
                continue;
            }
            match post(&tx, &candidate_id) {
                Ok(Some(posted)) => match quiet(&tx, &posted) {
                    Ok(false) => {}
                    Ok(true) | Err(_) => {
                        retire.push(candidate_id);
                        continue;
                    }
                },
                _ => {
                    retire.push(candidate_id);
                    continue;
                }
            }
            if found.outcomes.len() < limit {
                found.outcomes.push(DiscordPendingOutcome {
                    candidate_id,
                    outcome,
                    intake_thread: row.intake.intake_thread,
                    intake_run_id: row.intake_run_id,
                    recorded_at,
                });
            }
        }
    }
    retire.sort();
    retire.dedup();
    for candidate_id in &retire {
        tx.execute(
            "UPDATE discord_candidates SET state='retired',reserved_core=NULL WHERE candidate_id=?1",
            [candidate_id],
        )?;
    }
    forget_retired_posts(&tx)?;
    found.retired += retire.len();
    tx.commit()?;
    Ok(found)
}

/// The intake run took the outcome into its history: the result receipt, set once. A replay finds
/// it and adds nothing. Only the run that proposed the candidate may take it.
pub(crate) fn commit_outcome_delivery_in(
    conn: &Connection,
    candidate_id: &str,
    outcome: DiscordCandidateOutcome,
    intake_run_id: &str,
    now_ms: i64,
) -> Result<DiscordOutcomeDelivery, StorageError> {
    if !valid_candidate_id(candidate_id) || !valid_key(intake_run_id) {
        return Ok(DiscordOutcomeDelivery::Refused);
    }
    let Ok(Some(row)) = stored(conn, candidate_id) else {
        return Ok(DiscordOutcomeDelivery::Refused);
    };
    if row.state != DiscordCandidateState::Delivered
        || row.intake_run_id != intake_run_id
        || !route_is_current(conn, &row)
    {
        return Ok(DiscordOutcomeDelivery::Refused);
    }
    let taken: Option<Option<String>> = conn
        .query_row(
            "SELECT delivered_run_id FROM discord_candidate_outcomes WHERE candidate_id=?1 AND outcome=?2",
            params![candidate_id, outcome.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    match taken {
        None => Ok(DiscordOutcomeDelivery::Refused),
        Some(Some(run)) if run == intake_run_id => Ok(DiscordOutcomeDelivery::AlreadyDelivered),
        Some(Some(_)) => Ok(DiscordOutcomeDelivery::Refused),
        Some(None) => {
            conn.execute(
                "UPDATE discord_candidate_outcomes SET delivered_at=?3,delivered_run_id=?4 WHERE candidate_id=?1 AND outcome=?2",
                params![candidate_id, outcome.as_str(), now_ms, intake_run_id],
            )?;
            Ok(DiscordOutcomeDelivery::Delivered)
        }
    }
}

pub(crate) fn commit_outcome_delivery(
    conn: &Connection,
    candidate_id: &str,
    outcome: DiscordCandidateOutcome,
    intake_run_id: &str,
    now_ms: i64,
) -> Result<DiscordOutcomeDelivery, StorageError> {
    let tx = immediate(conn)?;
    let result = commit_outcome_delivery_in(&tx, candidate_id, outcome, intake_run_id, now_ms)?;
    tx.commit()?;
    Ok(result)
}

/// A role change for `member` was reserved in `channel`: what they wrote, or what is in a thread they
/// created or started, and that no lead has taken yet, is retired now, with its post, in the
/// reservation's own transaction. It is not offered late when the quiet period ends. A room it
/// reserved stays spent.
pub(crate) fn retire_of_person_in(
    conn: &Connection,
    channel: &str,
    member: &str,
) -> Result<usize, StorageError> {
    let retired = conn.execute(
        "UPDATE discord_candidates SET state='retired',reserved_core=NULL
         WHERE state IN ('queued','reserved') AND candidate_id IN
           (SELECT p.candidate_id FROM discord_candidate_posts p
            WHERE p.channel_id=?1 AND (p.author_id=?2 OR EXISTS
              (SELECT 1 FROM discord_threads t WHERE t.channel_id=p.channel_id
                 AND t.generation=p.generation AND t.thread_id=p.thread_id
                 AND (t.creator_id=?2 OR t.starter_id=?2))))",
        params![channel, member],
    )?;
    forget_retired_posts(conn)?;
    Ok(retired)
}

/// A look at Discord showed the candidate must not be shown: it is retired, with its message, and
/// is not offered late if the cause goes away. `true` when a live candidate was retired.
pub(crate) fn retire(conn: &Connection, candidate_id: &str) -> Result<bool, StorageError> {
    if !valid_candidate_id(candidate_id) {
        return Ok(false);
    }
    let tx = immediate(conn)?;
    let retired = tx.execute(
        "UPDATE discord_candidates SET state='retired',reserved_core=NULL WHERE candidate_id=?1 AND state!='retired'",
        [candidate_id],
    )? > 0;
    forget_retired_posts(&tx)?;
    tx.commit()?;
    Ok(retired)
}

/// The head of a lead's queue was proposed under a source the owner has since taken out of the
/// configuration, as the ledger of the connection itself shows (`retired_through` reached its
/// generation): it is retired, with its message, so the one behind it is looked at. Only that
/// confirmation retires it. A ledger that cannot be read, a source with no row and a source that
/// is merely not served right now confirm nothing. `true` when a queued candidate was retired.
pub(crate) fn retire_if_source_removed(
    conn: &Connection,
    candidate_id: &str,
) -> Result<bool, StorageError> {
    if !valid_candidate_id(candidate_id) {
        return Ok(false);
    }
    let tx = immediate(conn)?;
    let Ok(Some(posted)) = post(&tx, candidate_id) else {
        return Ok(false);
    };
    let through: Result<Option<i64>, _> = tx
        .query_row(
            "SELECT retired_through FROM discord_scan_state WHERE channel_id=?1",
            [&posted.channel_id],
            |r| r.get(0),
        )
        .optional();
    let removed = matches!(
        through,
        Ok(Some(through)) if i64::try_from(posted.generation).is_ok_and(|generation| generation <= through)
    );
    if !removed {
        return Ok(false);
    }
    let retired = tx.execute(
        "UPDATE discord_candidates SET state='retired',reserved_core=NULL WHERE candidate_id=?1 AND state='queued'",
        [candidate_id],
    )? > 0;
    forget_retired_posts(&tx)?;
    tx.commit()?;
    Ok(retired)
}

/// The message of a candidate whose terminal word (`declined` or `completed`) the intake run took
/// into its history, for that run only: the one warrant for reading the post again to answer it.
/// `accepted` alone is none, and neither is a candidate of another run, of a route that moved on,
/// or one that was retired (its message is gone).
pub(crate) fn reread_post(
    conn: &Connection,
    candidate_id: &str,
    intake_run_id: &str,
) -> Result<Option<DiscordCandidatePost>, StorageError> {
    if !valid_candidate_id(candidate_id) || !valid_key(intake_run_id) {
        return Ok(None);
    }
    let Some(row) = stored(conn, candidate_id)? else {
        return Ok(None);
    };
    if row.state != DiscordCandidateState::Delivered
        || row.intake_run_id != intake_run_id
        || !route_is_current(conn, &row)
    {
        return Ok(None);
    }
    let terminal_taken: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_candidate_outcomes
           WHERE candidate_id=?1 AND outcome IN ('declined','completed') AND delivered_run_id=?2)",
        params![candidate_id, intake_run_id],
        |r| r.get(0),
    )?;
    if !terminal_taken {
        return Ok(None);
    }
    post(conn, candidate_id)
}

/// Whether a recorded outcome waits for the intake thread to take it (one that cannot be
/// delivered for good is not told apart here: a look at the outcomes decides).
pub(crate) fn outcomes_waiting(
    conn: &Connection,
    intake_thread: &str,
) -> Result<bool, StorageError> {
    if !valid_key(intake_thread) {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_candidate_outcomes o
           JOIN discord_candidates c ON c.candidate_id=o.candidate_id
         WHERE o.delivered_at IS NULL AND c.state='delivered' AND c.intake_thread=?1
           AND ?1 NOT IN (SELECT thread_id FROM thread_tombstones))",
        [intake_thread],
        |r| r.get(0),
    )?)
}

/// Whether the intake run took the outcome into its history.
pub(crate) fn outcome_taken(
    conn: &Connection,
    candidate_id: &str,
    outcome: DiscordCandidateOutcome,
    intake_run_id: &str,
) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_candidate_outcomes
           WHERE candidate_id=?1 AND outcome=?2 AND delivered_run_id=?3)",
        params![candidate_id, outcome.as_str(), intake_run_id],
        |r| r.get(0),
    )?)
}

/// The intakes some recorded outcome waits for, in order, after `after`: where a periodic look
/// starts. Only a candidate its lead took (and that is not retired) has one.
pub(crate) fn outcome_destinations(
    conn: &Connection,
    after: &str,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT c.intake_thread FROM discord_candidate_outcomes o
           JOIN discord_candidates c ON c.candidate_id=o.candidate_id
         WHERE o.delivered_at IS NULL AND c.state='delivered' AND c.intake_thread>?1
           AND c.intake_thread NOT IN (SELECT thread_id FROM thread_tombstones)
         ORDER BY c.intake_thread LIMIT 20",
    )?;
    Ok(statement
        .query_map([after], |r| r.get(0))?
        .filter_map(Result::ok)
        .collect())
}

/// The oldest candidate waiting for `lead_thread` that may be shown now: not held for the owner
/// (see [`release`]) and of an intake that still exists. A row that cannot be read is passed over;
/// the unattended room is the caller's to look at ([`budget`]).
pub(crate) fn next_queued(
    conn: &Connection,
    lead_thread: &str,
) -> Result<Option<DiscordQueuedCandidate>, StorageError> {
    if !valid_key(lead_thread) {
        return Ok(None);
    }
    let mut statement = conn.prepare(
        "SELECT c.candidate_id,c.project_key,c.intake_thread,c.intake_run_id,c.route_revision
         FROM discord_candidates c
         WHERE c.lead_thread=?1 AND c.state='queued'
           AND c.intake_thread NOT IN (SELECT thread_id FROM thread_tombstones)
           AND (c.held_epoch IS NULL OR c.held_epoch < COALESCE(
                (SELECT CASE WHEN typeof(b.epoch)='integer' THEN b.epoch END
                 FROM discord_candidate_budget b WHERE b.project_key=c.project_key),1))
         ORDER BY c.seq",
    )?;
    let mut rows = statement.query([lead_thread])?;
    while let Some(row) = rows.next()? {
        let decoded: rusqlite::Result<DiscordQueuedCandidate> = (|| {
            Ok(DiscordQueuedCandidate {
                candidate_id: row.get(0)?,
                project_key: row.get(1)?,
                intake_thread: row.get(2)?,
                intake_run_id: row.get(3)?,
                route_revision: row.get(4)?,
            })
        })();
        if let Ok(queued) = decoded
            && valid_candidate_id(&queued.candidate_id)
        {
            return Ok(Some(queued));
        }
    }
    Ok(None)
}

/// The leads some candidate waits for, in order, after `after`: where a periodic look starts.
pub(crate) fn leads_waiting(
    conn: &Connection,
    after: &str,
    limit: usize,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT lead_thread FROM discord_candidates
         WHERE state='queued' AND lead_thread>?1
           AND intake_thread NOT IN (SELECT thread_id FROM thread_tombstones)
         ORDER BY lead_thread LIMIT ?2",
    )?;
    Ok(statement
        .query_map(params![after, limit], |r| r.get::<_, String>(0))?
        .filter_map(Result::ok)
        .collect())
}

/// Where a candidate's message was shown to its intake. A row that cannot be read is an error.
pub(crate) fn announcement(
    conn: &Connection,
    candidate_id: &str,
) -> Result<Option<DiscordCandidateAnnouncement>, StorageError> {
    if !valid_candidate_id(candidate_id) {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT c.intake_thread,c.intake_run_id,s.call_id,s.result_ordinal,s.result_block,s.element,s.match_ref
             FROM discord_candidates c JOIN discord_candidate_sources s ON s.candidate_id=c.candidate_id
             WHERE c.candidate_id=?1",
            [candidate_id],
            |r| {
                Ok(DiscordCandidateAnnouncement {
                    candidate_id: candidate_id.to_owned(),
                    intake_thread: r.get(0)?,
                    intake_run_id: r.get(1)?,
                    source: DiscordCandidateSource {
                        call_id: r.get(2)?,
                        result_ordinal: r.get(3)?,
                        result_block: r.get(4)?,
                        element: r.get(5)?,
                        match_ref: r.get(6)?,
                    },
                })
            },
        )
        .optional()?)
}

/// Whether a lead run took any candidate into its history: such a history must keep a provenance
/// that can be read, or it is not shown.
pub(crate) fn received_by_run(conn: &Connection, run_id: &str) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_candidate_receipts WHERE lead_run_id=?1)",
        [run_id],
        |r| r.get(0),
    )?)
}

/// What the ledger says of a reserved candidate at the moment it would be shown.
enum Admit {
    /// Shown (or not reserved here at all: the commit decides, as for a replay).
    Go,
    /// Refused with nothing changed.
    Refused(&'static str),
    /// Closed for good, its room given back: the caller commits the change and then refuses.
    Retired(&'static str),
}

/// The checks every new `Reserved -> Delivered` makes in the transaction that commits it, the same
/// ones the reservation made: this core holds the reservation, the post can be read, the intake is
/// not deleted, nobody held quiet is behind it, the scope of the connection is current, and the
/// room is counted in the current intervention epoch. A candidate that is not reserved is left to
/// the commit (a replay finds its receipt and adds nothing). What cannot be read closes the way:
/// nothing is shown.
fn admit(
    conn: &Connection,
    candidate_id: &str,
    row: &Stored,
    core_epoch: &str,
) -> Result<Admit, StorageError> {
    if row.state != DiscordCandidateState::Reserved {
        return Ok(Admit::Go);
    }
    // Another core's call changes nothing of a reservation it does not hold.
    if row.reserved_core.as_deref() != Some(core_epoch) {
        return Ok(Admit::Refused("stale_candidate"));
    }
    let Ok(Some(posted)) = post(conn, candidate_id) else {
        return Ok(Admit::Refused("post_unreadable"));
    };
    let gone: bool = conn.query_row(
        "SELECT ?1 IN (SELECT thread_id FROM thread_tombstones)",
        [&row.intake.intake_thread],
        |r| r.get(0),
    )?;
    let retire = |why| -> Result<Admit, StorageError> {
        give_back_room(conn, row)?;
        conn.execute(
            "UPDATE discord_candidates SET state='retired',reserved_core=NULL,reserved_epoch=NULL WHERE candidate_id=?1",
            [candidate_id],
        )?;
        forget_retired_posts(conn)?;
        Ok(Admit::Retired(why))
    };
    if gone {
        return retire("intake_deleted");
    }
    if quiet(conn, &posted).unwrap_or(true) {
        return Ok(Admit::Refused("held_back"));
    }
    // What the ledger of the connection shows now, as at the reservation: the HTTP of the host was
    // asked outside this transaction and may be older than a change since.
    match scope_current(conn, &posted) {
        Ok(true) => {}
        Ok(false) => return retire("scope_moved"),
        Err(_) => return Ok(Admit::Refused("scope_unreadable")),
    }
    if !rebase_epoch(conn, candidate_id, row)? {
        return Ok(Admit::Refused("unattended_limit"));
    }
    Ok(Admit::Go)
}

/// The lead run's snapshot, the receipt of the candidate and its delivered state in one
/// transaction (the unattended room was taken when the candidate was reserved). A candidate that is
/// not reserved by this core for this lead, whose route moved on or whose author is held quiet since
/// is refused whole and the snapshot is not written. A replay after a lost acknowledgement finds the
/// receipt and adds nothing (`None`).
pub(crate) fn accept(
    conn: &Connection,
    candidate_id: &str,
    core_epoch: &str,
    write: SnapshotWrite,
    now_ns: i64,
) -> Result<Option<SnapshotReceipt>, StorageError> {
    let conflict = super::discord_notices::conflict;
    let tx = immediate(conn)?;
    let record = &write.record;
    if record.parent_run_id.is_some() || !valid_candidate_id(candidate_id) {
        return Err(conflict("snapshot_destination_mismatch"));
    }
    let Some(row) = stored(&tx, candidate_id).ok().flatten() else {
        return Err(conflict("stale_candidate"));
    };
    let now_ms = now_ns / 1_000_000;
    match admit(&tx, candidate_id, &row, core_epoch)? {
        Admit::Go => {}
        Admit::Refused(why) => return Err(conflict(why)),
        Admit::Retired(why) => {
            tx.commit()?;
            return Err(conflict(why));
        }
    }
    match commit_delivery_in(&tx, candidate_id, &record.run_id, core_epoch, now_ms)? {
        DiscordCandidateDelivery::AlreadyDelivered => return Ok(None),
        DiscordCandidateDelivery::Refused => return Err(conflict("stale_candidate")),
        DiscordCandidateDelivery::Committed => {}
    }
    let snapshot =
        crate::repo::thread_index::stage_snapshot(&tx, &write).map_err(StorageError::from)?;
    crate::repo::host_input_receipt::insert(
        &tx,
        &HostInputReceipt {
            prompt_id: format!("{DISCORD_CANDIDATE_RECEIPT_PREFIX}{candidate_id}"),
            run_id: record.run_id.clone(),
            root_run_id: record.run_id.clone(),
            text: String::new(),
            status: HostInputStatus::Delivered,
            reason: None,
            accepted_at_ns: now_ns,
            status_at_ns: now_ns,
            evidence_id: None,
            provenance: HostInputProvenance::DiscordCandidate {
                candidate_id: candidate_id.to_owned(),
                destination_thread_id: row.lead_thread,
            },
        },
    )?;
    tx.commit()?;
    Ok(Some(snapshot))
}

/// The live candidates of one intake, newest first, at most `limit`. A row that cannot be read is
/// left out: this is for the owner's screen and decides nothing.
pub(crate) fn overview(
    conn: &Connection,
    project_key: &str,
    intake_thread: &str,
    limit: usize,
) -> Result<Vec<DiscordCandidateOverview>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT c.candidate_id,c.lead_thread,c.state,c.outcome,
                p.guild_id,p.channel_id,p.thread_id,p.message_id,p.author_id,
                p.generation,p.policy,p.subscription
         FROM discord_candidates c JOIN discord_candidate_posts p ON p.candidate_id=c.candidate_id
         WHERE c.project_key=?1 AND c.intake_thread=?2
           AND c.state IN ('queued','reserved','delivered')
         ORDER BY c.seq DESC LIMIT ?3",
    )?;
    let rows = statement.query_map(params![project_key, intake_thread, limit], |r| {
        let state: String = r.get(2)?;
        let outcome: Option<String> = r.get(3)?;
        let thread: String = r.get(6)?;
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            state,
            outcome,
            DiscordCandidatePost {
                guild_id: r.get(4)?,
                channel_id: r.get(5)?,
                thread_id: (!thread.is_empty()).then_some(thread),
                message_id: r.get(7)?,
                author_id: r.get(8)?,
                generation: r.get(9)?,
                policy: r.get(10)?,
                subscription: r.get(11)?,
            },
        ))
    })?;
    let mut listed = Vec::new();
    for row in rows.filter_map(Result::ok) {
        let (candidate_id, lead_thread, state, outcome, post) = row;
        let Some(state) = DiscordCandidateState::parse(&state) else {
            continue;
        };
        let outcome = match outcome.as_deref() {
            None => None,
            Some(word) => match DiscordCandidateOutcome::parse(word) {
                Some(outcome) => Some(outcome),
                None => continue,
            },
        };
        listed.push(DiscordCandidateOverview {
            candidate_id,
            lead_thread,
            state,
            outcome,
            post,
        });
    }
    Ok(listed)
}

/// How many candidates wait for their lead and how many recorded outcomes wait for the intake.
pub(crate) fn waiting_counts(
    conn: &Connection,
    project_key: &str,
    intake_thread: &str,
) -> Result<DiscordCandidateWaiting, StorageError> {
    let for_lead: u32 = conn.query_row(
        "SELECT COUNT(*) FROM discord_candidates
         WHERE project_key=?1 AND intake_thread=?2 AND state IN ('queued','reserved')",
        params![project_key, intake_thread],
        |r| r.get(0),
    )?;
    let for_intake: u32 = conn.query_row(
        "SELECT COUNT(*) FROM discord_candidate_outcomes o
           JOIN discord_candidates c ON c.candidate_id=o.candidate_id
         WHERE o.delivered_at IS NULL AND c.state='delivered'
           AND c.project_key=?1 AND c.intake_thread=?2",
        params![project_key, intake_thread],
        |r| r.get(0),
    )?;
    Ok(DiscordCandidateWaiting {
        for_lead,
        for_intake,
    })
}
