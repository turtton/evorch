use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::github_binding::{GithubBindingRow, ObservedBinding};
use crate::github_candidate::*;
use crate::github_notice::{
    GITHUB_INBOX_PREFIX, GithubItemKind, GithubRowDiagnostic, github_author_withheld,
};
use crate::repo::{github_binding, github_notices};
use crate::thread_index::{SnapshotReceipt, SnapshotWrite};
use crate::{HostInputProvenance, HostInputReceipt, HostInputStatus, StorageError};

/// Retired candidates older than this are removed.
const RETIRED_KEPT_NS: i64 = 24 * 3_600_000_000_000;

/// The assignments of a retirement: every column a CHECK ties to the state gets a value the
/// retired state allows, so that a damaged row can be retired too.
macro_rules! retire {
    () => {
        "UPDATE github_candidates SET state = 'retired', reserved_core = NULL, \
         reserved_epoch = NULL, held_epoch = NULL, summary = NULL"
    };
}

/// A deleted intake thread's rows are left to its reclaim: an update of them must not be able to
/// fail the transaction of another thread's work.
macro_rules! live_thread {
    () => {
        "intake_thread NOT IN (SELECT thread_id FROM thread_tombstones)"
    };
}

const COLUMNS: &str = "candidate_id, binding_key, project_key, intake_thread, intake_run_id, \
                       generation, route_revision, lead_thread, repo, kind, number, \
                       author_login, summary, state, held_epoch, reserved_epoch, reserved_core, \
                       outcome, rowid";
const ROWID: usize = 18;

fn conflict(reason: &'static str) -> StorageError {
    StorageError::LaneDeliveryConflict(reason)
}

fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

/// `None` for a value that does not decode; any other error is not the row's fault.
fn decoded<T>(value: Result<T, StorageError>) -> Result<Option<T>, StorageError> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_data_decode_error() => Ok(None),
        Err(error) => Err(error),
    }
}

fn text(row: &Row<'_>, index: usize) -> Result<String, StorageError> {
    let value: String = row.get(index)?;
    if value.is_empty() {
        return Err(StorageError::OutOfRange("github candidate text"));
    }
    Ok(value)
}

fn positive(value: i64) -> Result<u64, StorageError> {
    u64::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(StorageError::OutOfRange("github candidate counter"))
}

fn valid_repo(repo: &str) -> bool {
    repo.split_once('/')
        .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'))
        && !repo.bytes().any(|b| b.is_ascii_uppercase())
}

struct Stored {
    rowid: i64,
    row: GithubCandidateRow,
    author_login: Option<String>,
    summary: Option<String>,
    held_epoch: Option<u64>,
    reserved_epoch: Option<u64>,
    reserved_core: Option<String>,
}

/// The one decoder of a candidate row. The constraints of the table are checked again, so a row
/// written around them does not decode either.
fn decode(row: &Row<'_>) -> Result<Stored, StorageError> {
    let optional = |index: usize| -> Result<Option<u64>, StorageError> {
        row.get::<_, Option<i64>>(index)?.map(positive).transpose()
    };
    let candidate_id = text(row, 0)?;
    let repo = text(row, 8)?;
    let kind = GithubItemKind::parse(&text(row, 9)?)
        .ok_or(StorageError::OutOfRange("github candidate kind"))?;
    let number = u32::try_from(row.get::<_, i64>(10)?)
        .ok()
        .filter(|number| (1..=i32::MAX as u32).contains(number))
        .ok_or(StorageError::OutOfRange("github candidate number"))?;
    let summary: Option<String> = row.get(12)?;
    let state = GithubCandidateState::parse(&text(row, 13)?)
        .ok_or(StorageError::OutOfRange("github candidate state"))?;
    let reserved_epoch = optional(15)?;
    let reserved_core: Option<String> = row.get(16)?;
    let outcome = row
        .get::<_, Option<String>>(17)?
        .map(|word| {
            GithubCandidateOutcome::parse(&word)
                .ok_or(StorageError::OutOfRange("github candidate outcome"))
        })
        .transpose()?;
    let waiting = matches!(
        state,
        GithubCandidateState::Queued | GithubCandidateState::Reserved
    );
    let reserved = state == GithubCandidateState::Reserved;
    let summary_fits = summary.as_ref().is_some_and(|summary| {
        (1..=GITHUB_CANDIDATE_SUMMARY_MAX_CHARS).contains(&summary.chars().count())
    });
    if !valid_github_candidate_id(&candidate_id)
        || !valid_repo(&repo)
        || reserved_core.is_some() != reserved
        || reserved_epoch.is_some() != reserved
        || summary_fits != waiting
        || summary.is_some() != waiting
        || (waiting && outcome.is_some())
    {
        return Err(StorageError::OutOfRange("github candidate row"));
    }
    Ok(Stored {
        rowid: row.get(ROWID)?,
        row: GithubCandidateRow {
            candidate_id,
            binding_key: text(row, 1)?,
            project_key: text(row, 2)?,
            intake_thread: text(row, 3)?,
            intake_run_id: text(row, 4)?,
            generation: positive(row.get(5)?)?,
            route_revision: positive(row.get(6)?)?,
            lead_thread: text(row, 7)?,
            repo,
            kind,
            number,
            state,
            outcome,
        },
        author_login: row.get(11)?,
        summary,
        held_epoch: optional(14)?,
        reserved_epoch,
        reserved_core,
    })
}

/// The candidate of an ID, if there is one. One that does not decode is an error.
fn stored(conn: &Connection, candidate_id: &str) -> Result<Option<Stored>, StorageError> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM github_candidates WHERE candidate_id = ?1"),
        [candidate_id],
        |row| Ok(decode(row)),
    )
    .optional()?
    .transpose()
}

/// [`stored`] for a caller that refuses what it cannot read.
fn readable(conn: &Connection, candidate_id: &str) -> Result<Option<Stored>, StorageError> {
    Ok(decoded(stored(conn, candidate_id))?.flatten())
}

/// The rows of a query over [`COLUMNS`]: the ones that decode, and the row IDs of the others.
fn scan(
    conn: &Connection,
    filter: &str,
    values: &[&dyn rusqlite::ToSql],
) -> Result<(Vec<Stored>, Vec<i64>), StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM github_candidates WHERE {filter} AND {} ORDER BY seq",
        live_thread!()
    ))?;
    let mut rows = statement.query(values)?;
    let (mut found, mut damaged) = (Vec::new(), Vec::new());
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(ROWID)?;
        match decoded(decode(row))? {
            Some(stored) => found.push(stored),
            None => damaged.push(rowid),
        }
    }
    Ok((found, damaged))
}

fn retire_row(conn: &Connection, rowid: i64, now_ns: i64) -> Result<(), StorageError> {
    conn.execute(
        concat!(
            retire!(),
            ", state_at_ns = ?2 WHERE rowid = ?1 AND ",
            live_thread!()
        ),
        params![rowid, now_ns],
    )?;
    Ok(())
}

fn set_aside(
    conn: &Connection,
    damaged: &[i64],
    binding: &str,
    now_ns: i64,
    diagnostics: &mut Vec<GithubRowDiagnostic>,
) -> Result<(), StorageError> {
    for rowid in damaged {
        retire_row(conn, *rowid, now_ns)?;
        github_notices::note(
            diagnostics,
            GithubRowDiagnostic::CANDIDATE_SET_ASIDE,
            Some(binding),
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct Route {
    lead_thread: Option<String>,
    revision: u64,
}

/// The stored route of a binding: `Err` for a row that does not decode, which is never "no lead"
/// and never a revision.
fn read_route(conn: &Connection, key: &str) -> Result<Result<Option<Route>, ()>, StorageError> {
    let found = conn
        .query_row(
            "SELECT lead_thread, route_revision FROM github_candidate_routes \
             WHERE binding_key = ?1",
            [key],
            |row| {
                Ok((|| -> Result<Route, StorageError> {
                    let lead_thread: Option<String> = row.get(0)?;
                    if lead_thread.as_deref() == Some("") {
                        return Err(StorageError::OutOfRange("github candidate lead"));
                    }
                    Ok(Route {
                        lead_thread,
                        revision: positive(row.get(1)?)?,
                    })
                })())
            },
        )
        .optional()?;
    match found {
        None => Ok(Ok(None)),
        Some(route) => Ok(decoded(route)?.map(Some).ok_or(())),
    }
}

/// Whether the route of the candidate's binding still is the one it was proposed under.
fn route_is_current(conn: &Connection, row: &GithubCandidateRow) -> Result<bool, StorageError> {
    Ok(matches!(
        read_route(conn, &row.binding_key)?,
        Ok(Some(route)) if route.revision == row.route_revision
            && route.lead_thread.as_deref() == Some(row.lead_thread.as_str())
    ))
}

fn write_route(
    conn: &Connection,
    key: &str,
    lead_thread: Option<&str>,
    revision: u64,
) -> Result<(), StorageError> {
    conn.execute(
        "DELETE FROM github_candidate_routes WHERE binding_key = ?1",
        [key],
    )?;
    conn.execute(
        "INSERT INTO github_candidate_routes(binding_key, lead_thread, route_revision) \
         VALUES (?1, ?2, ?3)",
        params![key, lead_thread, revision],
    )?;
    Ok(())
}

/// Retires what was proposed under an older route, delivered candidates included. The room a
/// reservation took stays spent.
fn retire_older(
    conn: &Connection,
    key: &str,
    revision: u64,
    now_ns: i64,
) -> Result<usize, StorageError> {
    Ok(conn.execute(
        concat!(
            retire!(),
            ", state_at_ns = ?3 WHERE binding_key = ?1 AND state IS NOT 'retired' \
             AND NOT (typeof(route_revision) = 'integer' AND route_revision >= ?2) AND ",
            live_thread!()
        ),
        params![key, revision, now_ns],
    )?)
}

/// What the route step of an observation did.
#[derive(Default)]
pub(crate) struct RouteStep {
    pub(crate) changed: bool,
    pub(crate) diagnostics: Vec<GithubRowDiagnostic>,
}

fn wall_clock_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok())
        .unwrap_or(0)
}

/// The candidate side of one observation, inside its transaction: moves the routes to the
/// observed leads and retires what the observation invalidates. A binding that is closed or not
/// listed by an unreadable file keeps its route and candidates.
pub(crate) fn apply_routes_in(
    conn: &Connection,
    observed: &[ObservedBinding],
    rows: &BTreeMap<String, GithubBindingRow>,
    counters: &mut github_binding::Counters,
) -> Result<RouteStep, StorageError> {
    let mut step = RouteStep::default();
    let now_ns = wall_clock_ns();
    for row in rows.values().filter(|row| row.removed) {
        let removed = Route {
            lead_thread: None,
            revision: row.config_revision,
        };
        if read_route(conn, &row.binding_key)? != Ok(Some(removed)) {
            write_route(conn, &row.binding_key, None, row.config_revision)?;
            retire_older(conn, &row.binding_key, row.config_revision, now_ns)?;
            step.changed = true;
        }
    }
    for seen in observed.iter().filter(|seen| seen.identity.is_some()) {
        let key = seen.binding_key.as_str();
        let Some(row) = rows.get(key).filter(|row| !row.removed) else {
            continue;
        };
        let lead = seen.lead.as_deref();
        match read_route(conn, key)? {
            Ok(None) => {
                write_route(conn, key, lead, row.config_revision)?;
                step.changed = true;
            }
            Ok(Some(route)) if route.lead_thread.as_deref() == lead => {}
            // The configuration digest covers the lead, so its revision was just issued.
            Ok(Some(_)) => {
                write_route(conn, key, lead, row.config_revision)?;
                retire_older(conn, key, row.config_revision, now_ns)?;
                note_route_change(conn, row, row.config_revision, lead.is_some(), now_ns)?;
                step.changed = true;
            }
            Err(()) => {
                let revision = counters.revision()?;
                write_route(conn, key, lead, revision)?;
                retire_older(conn, key, revision, now_ns)?;
                note_route_change(conn, row, revision, lead.is_some(), now_ns)?;
                github_notices::note(
                    &mut step.diagnostics,
                    GithubRowDiagnostic::ROUTE_REPLACED,
                    Some(key),
                );
                step.changed = true;
            }
        }
        let mut retired = conn.execute(
            concat!(
                retire!(),
                ", state_at_ns = ?3 WHERE binding_key = ?1 AND state IS NOT 'retired' \
                 AND generation IS NOT ?2 AND ",
                live_thread!()
            ),
            params![key, row.generation, now_ns],
        )?;
        if let Some(repos) = &seen.repos {
            let listed: Vec<String> = repos.iter().map(|repo| repo.to_ascii_lowercase()).collect();
            retired += conn.execute(
                concat!(
                    retire!(),
                    ", state_at_ns = ?3 WHERE binding_key = ?1 AND state IS NOT 'retired' \
                     AND repo NOT IN (SELECT value FROM json_each(?2)) AND ",
                    live_thread!()
                ),
                params![key, serde_json::Value::from(listed).to_string(), now_ns],
            )?;
        }
        step.changed |= retired > 0;
    }
    Ok(step)
}

/// The budget of a binding: `Err` for a row that does not decode.
fn read_budget(
    conn: &Connection,
    key: &str,
) -> Result<Result<GithubCandidateBudget, ()>, StorageError> {
    let found = conn
        .query_row(
            "SELECT epoch, presented FROM github_candidate_budget WHERE binding_key = ?1",
            [key],
            |row| {
                Ok((|| -> Result<GithubCandidateBudget, StorageError> {
                    Ok(GithubCandidateBudget {
                        epoch: positive(row.get(0)?)?,
                        presented: u64::try_from(row.get::<_, i64>(1)?)
                            .map_err(|_| StorageError::OutOfRange("github candidate budget"))?,
                    })
                })())
            },
        )
        .optional()?;
    match found {
        None => Ok(Ok(GithubCandidateBudget {
            epoch: 1,
            presented: 0,
        })),
        Some(budget) => Ok(decoded(budget)?.ok_or(())),
    }
}

fn take_room(conn: &Connection, key: &str, epoch: u64) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO github_candidate_budget(binding_key, epoch, presented) VALUES (?1, ?2, 1) \
         ON CONFLICT(binding_key) DO UPDATE SET presented = presented + 1",
        params![key, epoch],
    )?;
    Ok(())
}

fn validate_proposal(proposal: &GithubProposal) -> Result<(), StorageError> {
    let texts = [
        &proposal.intake_thread,
        &proposal.intake_run_id,
        &proposal.project_key,
        &proposal.lead_thread,
    ];
    let chars = proposal.summary.chars().count();
    if texts.iter().any(|value| value.is_empty())
        || !valid_github_candidate_id(&proposal.candidate_id)
        || !valid_repo(&proposal.repo)
        || !(1..=i32::MAX as u32).contains(&proposal.number)
        || !(1..=GITHUB_CANDIDATE_SUMMARY_MAX_CHARS).contains(&chars)
    {
        return Err(StorageError::Serialization(
            "github candidate: the proposal is not one".into(),
        ));
    }
    crate::entity::SecretGuard::from_env().check_text(
        "github_candidate",
        "summary",
        &proposal.summary,
    )
}

pub(crate) fn propose(
    conn: &Connection,
    proposal: &GithubProposal,
) -> Result<GithubProposeTx, StorageError> {
    validate_proposal(proposal)?;
    let tx = immediate(conn)?;
    let key = proposal.expect.binding_key.as_str();
    let mut diagnostics = Vec::new();
    let answer = |outcome, diagnostics| {
        Ok(GithubProposeTx {
            outcome,
            diagnostics,
        })
    };
    if !github_notices::fenced(&tx, &proposal.expect, &proposal.intake_thread)?
        || proposal
            .viewer_fence
            .as_ref()
            .is_some_and(|fence| !fence.holds())
    {
        return answer(GithubProposeOutcome::Stale, diagnostics);
    }
    let route = match read_route(&tx, key)? {
        Ok(Some(route))
            if route.lead_thread.as_deref() == Some(proposal.lead_thread.as_str())
                && proposal.lead_thread != proposal.intake_thread =>
        {
            route
        }
        _ => return answer(GithubProposeOutcome::Unavailable, diagnostics),
    };
    let now_ns = proposal.now_ns;
    let (_, damaged) = scan(
        &tx,
        "binding_key = ?1 AND state IN ('queued','reserved')",
        &[&key],
    )?;
    set_aside(&tx, &damaged, key, now_ns, &mut diagnostics)?;
    prune(&tx, key, now_ns)?;
    let kind = proposal.kind.as_str();
    let (live, damaged) = scan(
        &tx,
        "binding_key = ?1 AND generation = ?2 AND repo = ?3 AND kind = ?4 AND number = ?5 \
         AND state != 'retired'",
        &[
            &key,
            &proposal.expect.generation,
            &proposal.repo,
            &kind,
            &proposal.number,
        ],
    )?;
    set_aside(&tx, &damaged, key, now_ns, &mut diagnostics)?;
    for stored in live {
        if stored.row.route_revision == route.revision
            && stored.row.lead_thread == proposal.lead_thread
        {
            tx.commit()?;
            let existing = GithubProposeOutcome::Queued {
                candidate_id: stored.row.candidate_id,
                new: false,
            };
            return answer(existing, diagnostics);
        }
        retire_row(&tx, stored.rowid, now_ns)?;
    }
    let waiting: usize = tx.query_row(
        concat!(
            "SELECT COUNT(*) FROM github_candidates WHERE binding_key = ?1 \
             AND state IN ('queued','reserved') AND ",
            live_thread!()
        ),
        [key],
        |row| row.get(0),
    )?;
    if waiting >= GITHUB_CANDIDATE_PENDING_LIMIT {
        tx.commit()?;
        return answer(GithubProposeOutcome::Paused, diagnostics);
    }
    tx.execute(
        "INSERT INTO github_candidates(candidate_id, binding_key, project_key, intake_thread, \
         intake_run_id, generation, route_revision, lead_thread, repo, kind, number, \
         author_login, summary, state, enqueued_at_ns, state_at_ns) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,'queued',?14,?14)",
        params![
            proposal.candidate_id,
            key,
            proposal.project_key,
            proposal.intake_thread,
            proposal.intake_run_id,
            proposal.expect.generation,
            route.revision,
            proposal.lead_thread,
            proposal.repo,
            kind,
            proposal.number,
            proposal.author_login,
            proposal.summary,
            now_ns,
        ],
    )?;
    tx.commit()?;
    let queued = GithubProposeOutcome::Queued {
        candidate_id: proposal.candidate_id.clone(),
        new: true,
    };
    answer(queued, diagnostics)
}

/// The oldest candidate of a binding and lead that may be shown now, and its room taken, in one
/// transaction. A candidate that can never be shown again is retired on the way.
pub(crate) fn reserve(
    conn: &Connection,
    claim: &GithubCandidateClaim,
) -> Result<GithubCandidateReservation, StorageError> {
    let key = claim.binding_key.as_str();
    if [key, &claim.lead_thread, &claim.core_epoch]
        .iter()
        .any(|value| value.is_empty())
    {
        return Err(StorageError::Serialization(
            "github candidate: a claim requires a binding, a lead and a core".into(),
        ));
    }
    let tx = immediate(conn)?;
    let names_me = claim
        .ignore
        .iter()
        .chain(&claim.blocked)
        .any(|entry| entry == "@me");
    if claim.expect.binding_key != claim.binding_key
        || !github_binding::expect_current(&tx, &claim.expect)?
        || claim
            .viewer_fence
            .as_ref()
            .is_some_and(|fence| !fence.holds())
        || (names_me && claim.viewer_login.is_none())
    {
        return Ok(GithubCandidateReservation {
            result: GithubCandidateReserve::Stale,
            retired: 0,
            diagnostics: Vec::new(),
        });
    }
    let mut diagnostics = Vec::new();
    let budget = read_budget(&tx, key)?;
    let (queued, damaged) = scan(
        &tx,
        "binding_key = ?1 AND lead_thread = ?2 AND state = 'queued'",
        &[&key, &claim.lead_thread],
    )?;
    set_aside(&tx, &damaged, key, claim.now_ns, &mut diagnostics)?;
    let mut retired = 0;
    let mut chosen = None;
    for stored in queued {
        let listed = claim
            .repos
            .iter()
            .any(|repo| repo.eq_ignore_ascii_case(&stored.row.repo));
        if stored.row.generation != claim.expect.generation
            || !listed
            || !route_is_current(&tx, &stored.row)?
            || github_author_withheld(
                stored.author_login.as_deref(),
                &claim.ignore,
                &claim.blocked,
                claim.viewer_login.as_deref(),
            )
        {
            retire_row(&tx, stored.rowid, claim.now_ns)?;
            retired += 1;
            continue;
        }
        if stored.row.project_key != claim.project_key
            || stored.row.intake_thread != claim.intake_thread
        {
            set_aside(&tx, &[stored.rowid], key, claim.now_ns, &mut diagnostics)?;
            continue;
        }
        let held = matches!(
            (&budget, stored.held_epoch),
            (Ok(budget), Some(epoch)) if epoch >= budget.epoch
        );
        if chosen.is_none() && !held {
            chosen = Some(stored);
        }
    }
    let result = match (chosen, budget) {
        (None, _) => GithubCandidateReserve::NothingQueued,
        (Some(_), Err(())) => {
            github_notices::note(
                &mut diagnostics,
                GithubRowDiagnostic::CANDIDATE_BUDGET_UNREADABLE,
                Some(key),
            );
            GithubCandidateReserve::UnattendedLimit
        }
        (Some(_), Ok(budget)) if budget.presented >= GITHUB_CANDIDATE_UNATTENDED_LIMIT => {
            GithubCandidateReserve::UnattendedLimit
        }
        (Some(stored), Ok(budget)) => {
            tx.execute(
                "UPDATE github_candidates SET state = 'reserved', reserved_epoch = ?2, \
                 reserved_core = ?3, held_epoch = NULL, state_at_ns = ?4 WHERE rowid = ?1",
                params![stored.rowid, budget.epoch, claim.core_epoch, claim.now_ns],
            )?;
            take_room(&tx, key, budget.epoch)?;
            let row = stored.row;
            GithubCandidateReserve::Reserved(GithubReservedCandidate {
                candidate_id: row.candidate_id,
                intake_thread: row.intake_thread,
                intake_run_id: row.intake_run_id,
                project_key: row.project_key,
                lead_thread: row.lead_thread,
                generation: row.generation,
                route_revision: row.route_revision,
                epoch: budget.epoch,
                repo: row.repo,
                kind: row.kind,
                number: row.number,
                summary: stored.summary.unwrap_or_default(),
            })
        }
    };
    tx.commit()?;
    Ok(GithubCandidateReservation {
        result,
        retired,
        diagnostics,
    })
}

/// Whether the receipt of exactly this adoption is committed.
pub(crate) fn adopted(
    conn: &Connection,
    candidate_id: &str,
    lead_run_id: &str,
    generation: u64,
    route_revision: u64,
) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM github_candidate_receipts WHERE candidate_id = ?1 \
         AND lead_run_id = ?2 AND generation = ?3 AND route_revision = ?4)",
        params![candidate_id, lead_run_id, generation, route_revision],
        |row| row.get(0),
    )?)
}

/// Whether the run holds a readable receipt of the candidate as it was proposed, from the lead it
/// was proposed to.
fn holds_receipt(
    conn: &Connection,
    row: &GithubCandidateRow,
    lead_run_id: &str,
) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM github_candidate_receipts WHERE candidate_id = ?1 \
         AND lead_run_id = ?2 AND lead_thread = ?3 AND generation = ?4 AND route_revision = ?5)",
        params![
            row.candidate_id,
            lead_run_id,
            row.lead_thread,
            row.generation,
            row.route_revision
        ],
        |found| found.get(0),
    )?)
}

/// The first adoption of a reserved candidate: the lead run's snapshot, the receipts and the
/// delivered state commit together. A replay finds the receipt and adds nothing (`None`).
pub(crate) fn accept(
    conn: &Connection,
    accept: &GithubCandidateAccept,
    write: SnapshotWrite,
    now_ns: i64,
) -> Result<Option<SnapshotReceipt>, StorageError> {
    let tx = immediate(conn)?;
    let record = &write.record;
    if record.parent_run_id.is_some() || record.run_id.is_empty() {
        return Err(conflict("snapshot_destination_mismatch"));
    }
    let Some(stored) = readable(&tx, &accept.candidate_id)? else {
        return Err(conflict("stale_candidate"));
    };
    let row = &stored.row;
    if row.state == GithubCandidateState::Delivered {
        return if holds_receipt(&tx, row, &record.run_id)? {
            Ok(None)
        } else {
            Err(conflict("stale_candidate"))
        };
    }
    if row.state != GithubCandidateState::Reserved
        || stored.reserved_core.as_deref() != Some(accept.core_epoch.as_str())
    {
        return Err(conflict("stale_candidate"));
    }
    if !route_is_current(&tx, row)?
        || accept.expect.binding_key != row.binding_key
        || accept.expect.generation != row.generation
        || !github_binding::expect_current(&tx, &accept.expect)?
        || accept
            .viewer_fence
            .as_ref()
            .is_some_and(|fence| !fence.holds())
        || crate::repo::threads::thread_tombstoned(&tx, &row.intake_thread)?
    {
        return Err(conflict("stale_candidate"));
    }
    // A reservation of an earlier epoch took room that an intervention has reset since, so it
    // is taken again before the candidate is shown.
    let Ok(budget) = read_budget(&tx, &row.binding_key)? else {
        return Err(conflict("unattended_limit"));
    };
    if stored.reserved_epoch != Some(budget.epoch) {
        if budget.presented >= GITHUB_CANDIDATE_UNATTENDED_LIMIT {
            return Err(conflict("unattended_limit"));
        }
        take_room(&tx, &row.binding_key, budget.epoch)?;
    }
    tx.execute(
        "INSERT INTO github_candidate_receipts(candidate_id, lead_thread, lead_run_id, \
         route_revision, generation, received_at_ns) VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            row.candidate_id,
            row.lead_thread,
            record.run_id,
            row.route_revision,
            row.generation,
            now_ns
        ],
    )?;
    tx.execute(
        "UPDATE github_candidates SET state = 'delivered', reserved_core = NULL, \
         reserved_epoch = NULL, summary = NULL, state_at_ns = ?2 WHERE rowid = ?1",
        params![stored.rowid, now_ns],
    )?;
    let snapshot =
        crate::repo::thread_index::stage_snapshot(&tx, &write).map_err(StorageError::from)?;
    crate::repo::host_input_receipt::insert(
        &tx,
        &HostInputReceipt {
            prompt_id: format!("{GITHUB_CANDIDATE_RECEIPT_PREFIX}{}", row.candidate_id),
            run_id: record.run_id.clone(),
            root_run_id: record.run_id.clone(),
            text: String::new(),
            status: HostInputStatus::Delivered,
            reason: None,
            accepted_at_ns: now_ns,
            status_at_ns: now_ns,
            evidence_id: None,
            provenance: HostInputProvenance::GithubCandidate {
                candidate_id: row.candidate_id.clone(),
                destination_thread_id: row.lead_thread.clone(),
            },
        },
    )?;
    tx.commit()?;
    Ok(Some(snapshot))
}

/// A reserved candidate waits again. With `hold` it is not offered before the owner next acts on
/// the lead and its room stays spent; without, the room of the current epoch is returned.
fn release_in(
    conn: &Connection,
    stored: &Stored,
    hold: bool,
    now_ns: i64,
) -> Result<bool, StorageError> {
    let held = stored.reserved_epoch.filter(|_| hold);
    let released = conn.execute(
        concat!(
            "UPDATE github_candidates SET state = 'queued', reserved_core = NULL, \
             reserved_epoch = NULL, held_epoch = ?2, state_at_ns = ?3 WHERE rowid = ?1 AND ",
            live_thread!()
        ),
        params![stored.rowid, held, now_ns],
    )? == 1;
    if released
        && !hold
        && let Ok(budget) = read_budget(conn, &stored.row.binding_key)?
        && Some(budget.epoch) == stored.reserved_epoch
    {
        conn.execute(
            "UPDATE github_candidate_budget SET presented = MAX(presented - 1, 0) \
             WHERE binding_key = ?1",
            [&stored.row.binding_key],
        )?;
    }
    Ok(released)
}

pub(crate) fn release(
    conn: &Connection,
    candidate_id: &str,
    core_epoch: &str,
    hold: bool,
) -> Result<bool, StorageError> {
    let tx = immediate(conn)?;
    let Some(stored) = readable(&tx, candidate_id)?.filter(|stored| {
        stored.row.state == GithubCandidateState::Reserved
            && stored.reserved_core.as_deref() == Some(core_epoch)
    }) else {
        return Ok(false);
    };
    let released = release_in(&tx, &stored, hold, wall_clock_ns())?;
    tx.commit()?;
    Ok(released)
}

/// Reservations another core left behind ended in the dark: the candidates wait for the owner
/// and their room stays spent. Returns how many.
pub(crate) fn settle_orphans(conn: &Connection, core_epoch: &str) -> Result<usize, StorageError> {
    let tx = immediate(conn)?;
    let (orphans, _) = scan(
        &tx,
        "state = 'reserved' AND reserved_core IS NOT ?1",
        &[&core_epoch],
    )?;
    let mut settled = 0;
    for stored in &orphans {
        settled += usize::from(release_in(&tx, stored, true, wall_clock_ns())?);
    }
    tx.commit()?;
    Ok(settled)
}

/// The owner acted on a lead: the unattended count of every binding whose route names it starts
/// again. `false` when no route names it.
pub(crate) fn note_intervention(
    conn: &Connection,
    lead_thread: &str,
) -> Result<bool, StorageError> {
    let tx = immediate(conn)?;
    let keys: Vec<String> = tx
        .prepare(
            "SELECT binding_key FROM github_candidate_routes \
             WHERE lead_thread = ?1 AND typeof(binding_key) = 'text'",
        )?
        .query_map([lead_thread], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for key in &keys {
        let epoch = match read_budget(&tx, key)? {
            Ok(budget) => budget.epoch.saturating_add(1),
            // Beyond every epoch a candidate is held or reserved under.
            Err(()) => {
                let highest: i64 = tx.query_row(
                    "SELECT MAX(0, \
                     COALESCE(MAX(CASE WHEN typeof(held_epoch) = 'integer' THEN held_epoch END), 0), \
                     COALESCE(MAX(CASE WHEN typeof(reserved_epoch) = 'integer' \
                                  THEN reserved_epoch END), 0)) \
                     FROM github_candidates WHERE binding_key = ?1",
                    [key],
                    |row| row.get(0),
                )?;
                u64::try_from(highest).unwrap_or(0).saturating_add(1)
            }
        };
        tx.execute(
            "DELETE FROM github_candidate_budget WHERE binding_key = ?1",
            [key],
        )?;
        tx.execute(
            "INSERT INTO github_candidate_budget(binding_key, epoch, presented) \
             VALUES (?1, ?2, 0)",
            params![key, epoch],
        )?;
    }
    tx.commit()?;
    Ok(!keys.is_empty())
}

pub(crate) fn candidate(
    conn: &Connection,
    candidate_id: &str,
) -> Result<Option<GithubCandidateRow>, StorageError> {
    Ok(stored(conn, candidate_id)?.map(|stored| stored.row))
}

pub(crate) fn next_queued(
    conn: &Connection,
    binding_key: &str,
    lead_thread: &str,
) -> Result<Option<GithubQueuedCandidate>, StorageError> {
    // An unreadable budget reserves nothing; the row is still reported as waiting.
    let epoch = read_budget(conn, binding_key)?.map_or(u64::MAX, |budget| budget.epoch);
    let (queued, _) = scan(
        conn,
        "binding_key = ?1 AND lead_thread = ?2 AND state = 'queued'",
        &[&binding_key, &lead_thread],
    )?;
    Ok(queued
        .into_iter()
        .find(|stored| stored.held_epoch.is_none_or(|held| held < epoch))
        .map(|stored| {
            let row = stored.row;
            GithubQueuedCandidate {
                candidate_id: row.candidate_id,
                binding_key: row.binding_key,
                project_key: row.project_key,
                intake_thread: row.intake_thread,
                intake_run_id: row.intake_run_id,
                generation: row.generation,
                route_revision: row.route_revision,
            }
        }))
}

/// The bindings and leads with a waiting candidate, after `after`, in order.
pub(crate) fn leads_waiting(
    conn: &Connection,
    after: (&str, &str),
    limit: usize,
) -> Result<Vec<(String, String)>, StorageError> {
    let mut statement = conn.prepare(concat!(
        "SELECT DISTINCT binding_key, lead_thread FROM github_candidates \
         WHERE state = 'queued' AND typeof(binding_key) = 'text' \
         AND typeof(lead_thread) = 'text' AND (binding_key, lead_thread) > (?1, ?2) AND ",
        live_thread!(),
        " ORDER BY binding_key, lead_thread LIMIT ?3"
    ))?;
    let found = statement
        .query_map(params![after.0, after.1, limit], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        // Text that is not UTF-8 names nothing, and must not hide the other pairs.
        .filter_map(Result::ok)
        .collect();
    Ok(found)
}

pub(crate) fn budget(conn: &Connection, key: &str) -> Result<GithubCandidateBudget, StorageError> {
    read_budget(conn, key)?.map_err(|()| StorageError::OutOfRange("github candidate budget"))
}

/// What the lead run may read of a candidate now: it holds the receipt, and the candidate's
/// route, generation and intake thread are still current.
pub(crate) fn lead_read_target(
    conn: &Connection,
    candidate_id: &str,
    lead_run_id: &str,
    lead_thread: &str,
) -> Result<Option<GithubLeadReadTarget>, StorageError> {
    let Some(Stored { row, .. }) = readable(conn, candidate_id)? else {
        return Ok(None);
    };
    let generation_current = decoded(github_binding::row_of(conn, &row.binding_key))?
        .flatten()
        .is_some_and(|binding| !binding.removed && binding.generation == row.generation);
    if row.state != GithubCandidateState::Delivered
        || row.lead_thread != lead_thread
        || !holds_receipt(conn, &row, lead_run_id)?
        || !route_is_current(conn, &row)?
        || !generation_current
        || crate::repo::threads::thread_tombstoned(conn, &row.intake_thread)?
    {
        return Ok(None);
    }
    Ok(Some(GithubLeadReadTarget {
        binding_key: row.binding_key,
        generation: row.generation,
        intake_thread: row.intake_thread,
        repo: row.repo,
        kind: row.kind,
        number: row.number,
    }))
}

/// Whether the run ever took a candidate, from its candidate receipts or from the host input
/// receipts committed with them.
pub(crate) fn received_by(
    conn: &Connection,
    run_id: &str,
) -> Result<GithubCandidateReceived, StorageError> {
    let direct: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM github_candidate_receipts WHERE lead_run_id = ?1)",
        [run_id],
        |row| row.get(0),
    )?;
    // The end of the range is the prefix with its last character raised by one.
    let mut statement = conn.prepare(
        "SELECT substr(prompt_id, length(?2) + 1) FROM host_input_receipts \
         WHERE run_id = ?1 AND prompt_id >= ?2 AND prompt_id < 'github-candidate;'",
    )?;
    let mut rows = statement.query(params![run_id, GITHUB_CANDIDATE_RECEIPT_PREFIX])?;
    let mut found = GithubCandidateReceived {
        received: direct,
        unreadable: 0,
    };
    while let Some(row) = rows.next()? {
        found.received = true;
        let candidate_id: Option<String> = row.get(0).ok();
        let named: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM github_candidate_receipts WHERE candidate_id = ?1 \
             AND lead_run_id = ?2 AND typeof(lead_thread) = 'text' \
             AND typeof(route_revision) = 'integer' AND typeof(generation) = 'integer')",
            params![candidate_id, run_id],
            |row| row.get(0),
        )?;
        found.unreadable += usize::from(!named);
    }
    Ok(found)
}

/// Removes what ended long ago: retired candidates and delivered or obsolete inbox items.
pub(crate) fn prune(conn: &Connection, key: &str, now_ns: i64) -> Result<(), StorageError> {
    let kept_from = now_ns.saturating_sub(RETIRED_KEPT_NS);
    conn.execute(
        concat!(
            "DELETE FROM github_candidates WHERE binding_key = ?1 AND state = 'retired' \
             AND state_at_ns < ?2 AND ",
            live_thread!()
        ),
        params![key, kept_from],
    )?;
    conn.execute(
        concat!(
            "DELETE FROM github_intake_inbox WHERE binding_key = ?1 \
             AND state IN ('delivered','obsolete') AND state_at_ns < ?2 AND ",
            live_thread!()
        ),
        params![key, kept_from],
    )?;
    Ok(())
}

/// What an inbox item about a candidate is judged by.
pub(crate) struct InboxSubject {
    pub(crate) route_revision: u64,
    pub(crate) repo: String,
    pub(crate) author_login: Option<String>,
}

/// The candidate an inbox item is about, while it can be told to the intake: it is readable,
/// not retired and of the current route.
pub(crate) fn inbox_subject(
    conn: &Connection,
    candidate_id: &str,
) -> Result<Option<InboxSubject>, StorageError> {
    let Some(stored) = readable(conn, candidate_id)? else {
        return Ok(None);
    };
    if stored.row.state == GithubCandidateState::Retired || !route_is_current(conn, &stored.row)? {
        return Ok(None);
    }
    Ok(Some(InboxSubject {
        route_revision: stored.row.route_revision,
        repo: stored.row.repo,
        author_login: stored.author_login,
    }))
}

/// Tells a binding's intake that its lead changed, replacing an untold change. Nothing is
/// written for a binding without an intake conversation or with a deleted one: the insert
/// fence must not be able to fail the observation of the other bindings.
fn note_route_change(
    conn: &Connection,
    row: &GithubBindingRow,
    route_revision: u64,
    lead_set: bool,
    now_ns: i64,
) -> Result<(), StorageError> {
    let Some(thread) = row.intake_thread.as_deref().filter(|t| !t.is_empty()) else {
        return Ok(());
    };
    if crate::repo::threads::thread_tombstoned(conn, thread)? {
        return Ok(());
    }
    conn.execute(
        concat!(
            "DELETE FROM github_intake_inbox WHERE binding_key = ?1 AND kind = 'route_changed' \
             AND state = 'pending' AND ",
            live_thread!()
        ),
        [&row.binding_key],
    )?;
    conn.execute(
        "INSERT INTO github_intake_inbox(item_id, binding_key, intake_thread, generation, kind, \
         route_revision, lead_set, created_at_ns, state_at_ns) \
         VALUES (?1, ?2, ?3, ?4, 'route_changed', ?5, ?6, ?7, ?7)",
        params![
            github_notices::random_id(GITHUB_INBOX_PREFIX)?,
            row.binding_key,
            thread,
            row.generation,
            route_revision,
            lead_set,
            now_ns
        ],
    )?;
    Ok(())
}

/// Records what the lead run that took a candidate answers, and queues it for the intake.
pub(crate) fn record_reply(
    conn: &Connection,
    record: &GithubReplyRecord,
) -> Result<GithubReplyRecorded, StorageError> {
    if let GithubReply::Instruction(text) = &record.reply {
        if text.trim().is_empty() {
            return Err(StorageError::Serialization(
                "github candidate: an instruction has no text".into(),
            ));
        }
        crate::entity::SecretGuard::from_env().check_text("github_intake_inbox", "text", text)?;
    }
    let tx = immediate(conn)?;
    let Some(stored) = readable(&tx, &record.candidate_id)? else {
        return Ok(GithubReplyRecorded::Refused);
    };
    let row = &stored.row;
    if row.state != GithubCandidateState::Delivered
        || row.lead_thread != record.lead_thread
        || row.intake_run_id != record.intake_run_id
        || !holds_receipt(&tx, row, &record.lead_run_id)?
        || !route_is_current(&tx, row)?
        || record.expect.binding_key != row.binding_key
        || record.expect.generation != row.generation
        || !github_binding::expect_current(&tx, &record.expect)?
        || crate::repo::threads::thread_tombstoned(&tx, &row.intake_thread)?
    {
        return Ok(GithubReplyRecorded::Refused);
    }
    let (kind, word, text) = match &record.reply {
        GithubReply::State(state) => {
            match row.outcome {
                Some(previous) if previous == *state => return Ok(GithubReplyRecorded::Recorded),
                None | Some(GithubCandidateOutcome::Accepted) => {}
                Some(_) => return Ok(GithubReplyRecorded::Conflict),
            }
            tx.execute(
                "UPDATE github_candidates SET outcome = ?2 WHERE rowid = ?1",
                params![stored.rowid, state.as_str()],
            )?;
            ("state", Some(state.as_str()), None)
        }
        GithubReply::Instruction(text) => {
            let waiting: usize = tx.query_row(
                concat!(
                    "SELECT COUNT(*) FROM github_intake_inbox WHERE binding_key = ?1 \
                     AND kind = 'instruction' AND state = 'pending' AND ",
                    live_thread!()
                ),
                [&row.binding_key],
                |found| found.get(0),
            )?;
            if waiting >= GITHUB_PENDING_INSTRUCTIONS_MAX {
                return Ok(GithubReplyRecorded::InstructionLimit);
            }
            ("instruction", None, Some(text.as_str()))
        }
    };
    tx.execute(
        "INSERT INTO github_intake_inbox(item_id, binding_key, intake_thread, generation, kind, \
         candidate_id, route_revision, word, text, lead_run_id, created_at_ns, state_at_ns) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
        params![
            github_notices::random_id(GITHUB_INBOX_PREFIX)?,
            row.binding_key,
            row.intake_thread,
            row.generation,
            kind,
            row.candidate_id,
            row.route_revision,
            word,
            text,
            record.lead_run_id,
            record.now_ns
        ],
    )?;
    tx.commit()?;
    Ok(GithubReplyRecorded::Recorded)
}
