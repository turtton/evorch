use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::github_binding::GithubExpect;
use crate::github_candidate::GithubCandidateOutcome;
use crate::github_notice::*;
use crate::lenient::Skipped;
use crate::repo::{github_binding, github_candidates};
use crate::thread_index::{SnapshotReceipt, SnapshotWrite};
use crate::{HostInputProvenance, HostInputReceipt, HostInputStatus, StorageError};

const HOUR_NS: i64 = 3_600_000_000_000;
const CLAIM_PREFIX: &str = "gclm-";
/// Slot rows older than this no longer count for any budget.
const SLOT_KEPT_NS: i64 = 2 * HOUR_NS;
/// Adopted and obsolete notices older than this are removed.
const NOTICE_KEPT_NS: i64 = 24 * HOUR_NS;

fn conflict(reason: &'static str) -> StorageError {
    StorageError::LaneDeliveryConflict(reason)
}

fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

/// Adds one repaired or removed row to the diagnostics of its code and binding.
pub(crate) fn note(list: &mut Vec<GithubRowDiagnostic>, code: &'static str, binding: Option<&str>) {
    let found = list
        .iter_mut()
        .find(|d| d.code == code && d.binding.as_deref() == binding);
    match found {
        Some(diagnostic) => diagnostic.rows += 1,
        None => list.push(GithubRowDiagnostic {
            code,
            binding: binding.map(str::to_owned),
            rows: 1,
        }),
    }
}

fn valid_repo(repo: &str) -> bool {
    repo.split_once('/')
        .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'))
        && !repo.bytes().any(|b| b.is_ascii_uppercase())
}

fn valid_cursor(cursor: &str) -> bool {
    (1..=256).contains(&cursor.len())
        && cursor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b))
}

fn valid_author(author: &str) -> bool {
    let account = author.strip_suffix("[bot]").unwrap_or(author);
    (1..=39).contains(&account.len())
        && account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The characters of an RFC 3339 time; the host parses the value before storing it.
fn valid_time(text: &str) -> bool {
    (20..=35).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || b"-:.+TtZz".contains(&b))
}

/// The state a transaction may write under: the binding row decodes, is not removed, is still
/// at the expected generation and revision and names this thread, which is not deleted.
pub(crate) fn fenced(
    conn: &Connection,
    expect: &GithubExpect,
    thread: &str,
) -> Result<bool, StorageError> {
    if !github_binding::expect_current(conn, expect)? {
        return Ok(false);
    }
    let named = github_binding::row_of(conn, &expect.binding_key)?
        .is_some_and(|row| row.intake_thread.as_deref() == Some(thread));
    Ok(named && !crate::repo::threads::thread_tombstoned(conn, thread)?)
}

#[derive(Debug, Clone, Copy, Default)]
struct PollState {
    round_seq: u64,
    delivered: u64,
    rotation: u64,
}

const POLL_COLUMNS: &str = "round_seq, delivered_round_seq, rotation";

fn count_at(row: &Row<'_>, index: usize) -> Result<u64, StorageError> {
    u64::try_from(row.get::<_, i64>(index)?)
        .map_err(|_| StorageError::OutOfRange("github poll counter"))
}

fn decode_poll(row: &Row<'_>) -> Result<PollState, StorageError> {
    let state = PollState {
        round_seq: count_at(row, 0)?,
        delivered: count_at(row, 1)?,
        rotation: count_at(row, 2)?,
    };
    if state.delivered > state.round_seq {
        return Err(StorageError::OutOfRange("github delivered round"));
    }
    Ok(state)
}

/// The stored poll state. `Err` with the highest counter still readable when it is damaged.
fn read_poll(conn: &Connection, key: &str) -> Result<Result<PollState, u64>, StorageError> {
    let found = conn
        .query_row(
            &format!("SELECT {POLL_COLUMNS} FROM github_poll_state WHERE binding_key = ?1"),
            [key],
            |row| {
                let readable = (0..2)
                    .filter_map(|index| count_at(row, index).ok())
                    .max()
                    .unwrap_or(0);
                Ok((decode_poll(row), readable))
            },
        )
        .optional()?;
    match found {
        None => Ok(Ok(PollState::default())),
        Some((Ok(state), _)) => Ok(Ok(state)),
        Some((Err(error), readable)) if error.is_data_decode_error() => Ok(Err(readable)),
        Some((Err(error), _)) => Err(error),
    }
}

fn write_poll(conn: &Connection, key: &str, state: PollState) -> Result<(), StorageError> {
    conn.execute(
        "DELETE FROM github_poll_state WHERE binding_key = ?1",
        [key],
    )?;
    conn.execute(
        "INSERT INTO github_poll_state(binding_key, round_seq, delivered_round_seq, rotation) \
         VALUES (?1, ?2, ?3, ?4)",
        params![key, state.round_seq, state.delivered, state.rotation],
    )?;
    Ok(())
}

/// The poll state, with a damaged row replaced by one whose round is already delivered.
fn repaired_poll(
    conn: &Connection,
    key: &str,
    diagnostics: &mut Vec<GithubRowDiagnostic>,
) -> Result<PollState, StorageError> {
    match read_poll(conn, key)? {
        Ok(state) => Ok(state),
        Err(readable) => {
            let spent = PollState {
                round_seq: readable,
                delivered: readable,
                rotation: 0,
            };
            write_poll(conn, key, spent)?;
            note(diagnostics, GithubRowDiagnostic::QUARANTINED, Some(key));
            Ok(spent)
        }
    }
}

fn decode_scan(row: &Row<'_>) -> Result<GithubScanRow, StorageError> {
    let repo: String = row.get(0)?;
    let kind = GithubItemKind::parse(&row.get::<_, String>(1)?)
        .ok_or(StorageError::OutOfRange("github scan kind"))?;
    let cursor: Option<String> = row.get(2)?;
    if !valid_repo(&repo) || cursor.as_deref().is_some_and(|c| !valid_cursor(c)) {
        return Err(StorageError::OutOfRange("github scan row"));
    }
    Ok(GithubScanRow { repo, kind, cursor })
}

/// The readable scan rows of a binding, and the row IDs of the ones that are not.
fn scan_rows(conn: &Connection, key: &str) -> Result<(Vec<GithubScanRow>, Vec<i64>), StorageError> {
    let mut statement = conn.prepare_cached(
        "SELECT repo, kind, cursor, rowid FROM github_scan_state WHERE binding_key = ?1 \
         ORDER BY repo, kind",
    )?;
    let mut rows = statement.query([key])?;
    let mut skipped = Skipped::default();
    let (mut readable, mut damaged) = (Vec::new(), Vec::new());
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(3)?;
        match skipped.row(decode_scan(row))? {
            Some(scan) => readable.push(scan),
            None => damaged.push(rowid),
        }
    }
    Ok((readable, damaged))
}

const NOTICE_COLUMNS: &str = "notice_id, binding_key, intake_thread, generation, repo, kind, \
                              number, created_at, author_login, state, receipt_prompt_id, \
                              state_at_ns, rowid";
const NOTICE_ROWID: usize = 12;

struct StoredNotice {
    binding_key: String,
    intake_thread: String,
    generation: u64,
    author_login: Option<String>,
    state: String,
    notice: GithubNotice,
}

impl StoredNotice {
    /// The same item of the same binding generation.
    fn same_item(&self, key: &str, generation: u64, notice: &GithubNotice) -> bool {
        self.binding_key == key
            && self.generation == generation
            && self.notice.repo == notice.repo
            && self.notice.kind == notice.kind
            && self.notice.number == notice.number
    }
}

fn decode_notice(row: &Row<'_>) -> Result<StoredNotice, StorageError> {
    let damaged = || StorageError::OutOfRange("github notice");
    let notice_id: String = row.get(0)?;
    let binding_key: String = row.get(1)?;
    let intake_thread: String = row.get(2)?;
    let generation = u64::try_from(row.get::<_, i64>(3)?)
        .ok()
        .filter(|g| *g > 0)
        .ok_or_else(damaged)?;
    let repo: String = row.get(4)?;
    let kind = GithubItemKind::parse(&row.get::<_, String>(5)?).ok_or_else(damaged)?;
    let number = u32::try_from(row.get::<_, i64>(6)?)
        .ok()
        .filter(|n| (1..=i32::MAX as u32).contains(n))
        .ok_or_else(damaged)?;
    let created_at: Option<String> = row.get(7)?;
    let author_login: Option<String> = row.get(8)?;
    let state: String = row.get(9)?;
    let receipt: Option<String> = row.get(10)?;
    row.get::<_, i64>(11)?;
    let expected_receipt =
        (state == "adopted").then(|| format!("{GITHUB_NOTICE_RECEIPT_PREFIX}{notice_id}"));
    if binding_key.is_empty()
        || intake_thread.is_empty()
        || !valid_repo(&repo)
        || created_at.as_deref().is_some_and(|t| !valid_time(t))
        || author_login.as_deref().is_some_and(|a| !valid_author(a))
        || !matches!(state.as_str(), "pending" | "adopted" | "obsolete")
        // The ID names the receipt, so an empty or foreign one would fail the whole batch.
        || notice_id != github_notice_id(&binding_key, generation, &repo, kind, number)
        || receipt != expected_receipt
    {
        return Err(damaged());
    }
    Ok(StoredNotice {
        binding_key,
        intake_thread,
        generation,
        author_login,
        state,
        notice: GithubNotice {
            notice_id,
            repo,
            kind,
            number,
            created_at,
        },
    })
}

/// The stored row of a notice ID: its row ID, and the notice when it decodes.
type Found = (i64, Option<StoredNotice>, Option<String>);

fn notice_row(conn: &Connection, notice_id: &str) -> Result<Option<Found>, StorageError> {
    let found = conn
        .query_row(
            &format!("SELECT {NOTICE_COLUMNS} FROM github_notices WHERE notice_id = ?1"),
            [notice_id],
            |row| {
                Ok((
                    row.get::<_, i64>(NOTICE_ROWID)?,
                    decode_notice(row),
                    row.get::<_, String>(1).ok(),
                ))
            },
        )
        .optional()?;
    match found {
        None => Ok(None),
        Some((rowid, decoded, key)) => Ok(Some((rowid, Skipped::default().row(decoded)?, key))),
    }
}

fn delete_notice(conn: &Connection, rowid: i64) -> Result<(), StorageError> {
    conn.execute("DELETE FROM github_notices WHERE rowid = ?1", [rowid])?;
    Ok(())
}

fn pending_count(conn: &Connection, key: &str) -> Result<usize, StorageError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM github_notices WHERE binding_key = ?1 AND state = 'pending'",
        [key],
        |row| row.get(0),
    )?)
}

pub(crate) fn round_plan(conn: &Connection, key: &str) -> Result<GithubRoundPlan, StorageError> {
    Ok(GithubRoundPlan {
        pending: pending_count(conn, key)?,
        rotation: read_poll(conn, key)?.map_or(0, |state| state.rotation),
        scans: scan_rows(conn, key)?.0,
    })
}

/// One polling round: the scan positions, the new notices and the round token, together.
pub(crate) fn commit_round(
    conn: &Connection,
    commit: &RoundCommit,
) -> Result<GithubRoundTx, StorageError> {
    let tx = immediate(conn)?;
    let key = commit.expect.binding_key.as_str();
    let mut diagnostics = Vec::new();
    if !fenced(&tx, &commit.expect, &commit.intake_thread)? {
        return Ok(GithubRoundTx {
            outcome: GithubRoundOutcome::Stale,
            diagnostics,
        });
    }
    let poll = repaired_poll(&tx, key, &mut diagnostics)?;
    for rowid in scan_rows(&tx, key)?.1 {
        tx.execute("DELETE FROM github_scan_state WHERE rowid = ?1", [rowid])?;
        note(
            &mut diagnostics,
            GithubRowDiagnostic::SYNC_INCOMPLETE,
            Some(key),
        );
    }
    for scan in &commit.scans {
        tx.execute(
            "INSERT INTO github_scan_state(binding_key, repo, kind, cursor) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(binding_key, repo, kind) DO UPDATE SET cursor = excluded.cursor",
            params![key, scan.repo, scan.kind.as_str(), scan.cursor],
        )?;
    }
    let mut inserted = 0;
    for input in &commit.notices {
        inserted += usize::from(insert_notice(&tx, commit, input, &mut diagnostics)?);
    }
    if inserted > 0 && pending_count(&tx, key)? > GITHUB_PENDING_MAX {
        return Err(conflict("github_pending_full"));
    }
    let round_seq = poll
        .round_seq
        .checked_add(1)
        .ok_or(StorageError::OutOfRange("github round counter"))?;
    write_poll(
        &tx,
        key,
        PollState {
            round_seq,
            rotation: commit.rotation,
            ..poll
        },
    )?;
    tx.execute(
        "DELETE FROM github_notices WHERE binding_key = ?1 AND state <> 'pending' \
         AND state_at_ns < ?2",
        params![key, commit.now_ns.saturating_sub(NOTICE_KEPT_NS)],
    )?;
    tx.commit()?;
    Ok(GithubRoundTx {
        outcome: GithubRoundOutcome::Committed {
            round_seq,
            inserted,
        },
        diagnostics,
    })
}

/// Stores one new item. `false` when the same notice is already stored. A stored row under the
/// same ID that is not this item is removed first; any failure fails the round.
fn insert_notice(
    conn: &Connection,
    commit: &RoundCommit,
    input: &GithubNoticeInput,
    diagnostics: &mut Vec<GithubRowDiagnostic>,
) -> Result<bool, StorageError> {
    let key = commit.expect.binding_key.as_str();
    let generation = commit.expect.generation;
    if !valid_repo(&input.repo)
        || input.created_at.as_deref().is_some_and(|t| !valid_time(t))
        || input
            .author_login
            .as_deref()
            .is_some_and(|a| !valid_author(a))
    {
        return Err(conflict("github_notice_invalid"));
    }
    let notice = GithubNotice {
        notice_id: github_notice_id(key, generation, &input.repo, input.kind, input.number),
        repo: input.repo.clone(),
        kind: input.kind,
        number: input.number,
        created_at: input.created_at.clone(),
    };
    if let Some((rowid, stored, stored_key)) = notice_row(conn, &notice.notice_id)? {
        if stored.is_some_and(|stored| stored.same_item(key, generation, &notice)) {
            return Ok(false);
        }
        delete_notice(conn, rowid)?;
        note(
            diagnostics,
            GithubRowDiagnostic::QUARANTINED,
            stored_key.as_deref(),
        );
    }
    conn.execute(
        "INSERT INTO github_notices(notice_id, binding_key, intake_thread, generation, repo, \
         kind, number, created_at, author_login, state, state_at_ns) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', ?10)",
        params![
            notice.notice_id,
            key,
            commit.intake_thread,
            generation,
            notice.repo,
            notice.kind.as_str(),
            notice.number,
            notice.created_at,
            input.author_login,
            commit.now_ns
        ],
    )?;
    Ok(true)
}

/// Repairs and prunes the slot rows. A damaged row never becomes a free slot: an unreadable
/// or future time becomes now, and an unreadable binding counts for every binding.
fn maintain_slots(
    conn: &Connection,
    now_ns: i64,
    diagnostics: &mut Vec<GithubRowDiagnostic>,
) -> Result<(), StorageError> {
    let mut statement =
        conn.prepare("SELECT rowid, binding_key, claimed_at_ns FROM github_wake_slots")?;
    let mut rows = statement.query([])?;
    let mut damaged: Vec<(i64, Option<String>, i64)> = Vec::new();
    while let Some(row) = rows.next()? {
        let key: Result<Option<String>, _> = row.get(1);
        let time = row
            .get::<_, i64>(2)
            .ok()
            .filter(|time| *time > 0 && *time <= now_ns);
        let key_readable = key.as_ref().is_ok_and(|k| k.as_deref() != Some(""));
        if !key_readable || time.is_none() {
            let key = key.ok().flatten().filter(|k| !k.is_empty());
            damaged.push((row.get(0)?, key, time.unwrap_or(now_ns)));
        }
    }
    drop(rows);
    for (rowid, key, time) in damaged {
        // The row is written anew, so no other damaged column can refuse the repair.
        conn.execute("DELETE FROM github_wake_slots WHERE rowid = ?1", [rowid])?;
        insert_slot(conn, &random_id(CLAIM_PREFIX)?, key.as_deref(), "", 0, time)?;
        note(
            diagnostics,
            GithubRowDiagnostic::QUARANTINED,
            key.as_deref(),
        );
    }
    conn.execute(
        "DELETE FROM github_wake_slots WHERE claimed_at_ns < ?1",
        [now_ns.saturating_sub(SLOT_KEPT_NS)],
    )?;
    Ok(())
}

/// `prefix` followed by 32 random hex characters.
pub(crate) fn random_id(prefix: &str) -> Result<String, StorageError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| StorageError::Io("random source unavailable".into()))?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{prefix}{hex}"))
}

fn insert_slot(
    conn: &Connection,
    claim_id: &str,
    key: Option<&str>,
    run_id: &str,
    round_seq: u64,
    claimed_at_ns: i64,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO github_wake_slots(claim_id, binding_key, run_id, round_seq, \
         claimed_at_ns) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![claim_id, key, run_id, round_seq, claimed_at_ns],
    )?;
    Ok(())
}

pub(crate) fn claim(
    conn: &Connection,
    request: &ClaimRequest,
) -> Result<GithubClaimTx, StorageError> {
    let tx = immediate(conn)?;
    let mut diagnostics = Vec::new();
    maintain_slots(&tx, request.now_ns, &mut diagnostics)?;
    let outcome = claim_in(&tx, request, &mut diagnostics)?;
    tx.commit()?;
    Ok(GithubClaimTx {
        outcome,
        diagnostics,
    })
}

/// Reads every pending row of the binding. A row that does not decode is removed, and one of
/// another generation or thread can never be delivered: generations are not issued twice.
fn pending_candidates(
    conn: &Connection,
    request: &ClaimRequest,
    diagnostics: &mut Vec<GithubRowDiagnostic>,
) -> Result<Vec<StoredNotice>, StorageError> {
    let key = request.expect.binding_key.as_str();
    let mut statement = conn.prepare(&format!(
        "SELECT {NOTICE_COLUMNS} FROM github_notices \
         WHERE binding_key = ?1 AND state = 'pending' ORDER BY seq"
    ))?;
    let mut rows = statement.query([key])?;
    let mut skipped = Skipped::default();
    let mut candidates = Vec::new();
    let (mut damaged, mut retired) = (Vec::new(), Vec::new());
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(NOTICE_ROWID)?;
        match skipped.row(decode_notice(row))? {
            Some(stored)
                if stored.generation == request.expect.generation
                    && stored.intake_thread == request.intake_thread =>
            {
                candidates.push(stored);
            }
            Some(stored) => retired.push(stored.notice.notice_id),
            None => damaged.push(rowid),
        }
    }
    drop(rows);
    for rowid in damaged {
        delete_notice(conn, rowid)?;
        note(diagnostics, GithubRowDiagnostic::QUARANTINED, Some(key));
    }
    for notice_id in retired {
        make_obsolete(conn, &notice_id, request.now_ns)?;
    }
    Ok(candidates)
}

fn make_obsolete(conn: &Connection, notice_id: &str, now_ns: i64) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE github_notices SET state = 'obsolete', state_at_ns = ?2 \
         WHERE notice_id = ?1 AND state = 'pending'",
        params![notice_id, now_ns],
    )?;
    Ok(())
}

/// A pending inbox item as stored.
struct StoredInbox {
    item: GithubInboxItem,
    intake_thread: String,
    generation: u64,
    route_revision: u64,
}

const INBOX_COLUMNS: &str = "item_id, intake_thread, generation, route_revision, kind, \
                             candidate_id, word, text, lead_set, rowid";
const INBOX_ROWID: usize = 9;

fn decode_inbox(row: &Row<'_>) -> Result<StoredInbox, StorageError> {
    let damaged = || StorageError::OutOfRange("github intake inbox");
    let text = |index: usize| -> Result<String, StorageError> {
        let value: String = row.get(index)?;
        (!value.is_empty()).then_some(value).ok_or_else(damaged)
    };
    let positive = |index: usize| -> Result<u64, StorageError> {
        u64::try_from(row.get::<_, i64>(index)?)
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(damaged)
    };
    let body = match text(4)?.as_str() {
        "state" => GithubInboxBody::State {
            candidate_id: text(5)?,
            state: GithubCandidateOutcome::parse(&text(6)?).ok_or_else(damaged)?,
        },
        "instruction" => GithubInboxBody::Instruction {
            candidate_id: text(5)?,
            text: text(7)?,
        },
        "route_changed" => GithubInboxBody::RouteChanged {
            lead_set: match row.get::<_, i64>(8)? {
                0 => false,
                1 => true,
                _ => return Err(damaged()),
            },
        },
        _ => return Err(damaged()),
    };
    Ok(StoredInbox {
        item: GithubInboxItem {
            item_id: text(0)?,
            body,
        },
        intake_thread: text(1)?,
        generation: positive(2)?,
        route_revision: positive(3)?,
    })
}

fn candidate_of(body: &GithubInboxBody) -> Option<&str> {
    match body {
        GithubInboxBody::State { candidate_id, .. }
        | GithubInboxBody::Instruction { candidate_id, .. } => Some(candidate_id),
        GithubInboxBody::RouteChanged { .. } => None,
    }
}

fn make_inbox_obsolete(conn: &Connection, item_id: &str, now_ns: i64) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE github_intake_inbox SET state = 'obsolete', text = NULL, state_at_ns = ?2 \
         WHERE item_id = ?1 AND state = 'pending' \
           AND intake_thread NOT IN (SELECT thread_id FROM thread_tombstones)",
        params![item_id, now_ns],
    )?;
    Ok(())
}

/// An inbox item that can still be told and, when it is about a candidate, that candidate's
/// author.
type CurrentInbox = (GithubInboxItem, Option<Option<String>>);

/// The pending inbox items of the binding that can still be told, oldest first, each with the
/// author of its candidate. A row that does not decode is removed; an item of another
/// generation or thread, or about a candidate that is gone, retired, of another route or of an
/// unlisted repository, is obsolete. Authors are not judged here: who `@me` is may be unknown.
fn pending_inbox(
    conn: &Connection,
    request: &ClaimRequest,
    diagnostics: &mut Vec<GithubRowDiagnostic>,
) -> Result<Vec<CurrentInbox>, StorageError> {
    let key = request.expect.binding_key.as_str();
    let mut statement = conn.prepare(&format!(
        "SELECT {INBOX_COLUMNS} FROM github_intake_inbox \
         WHERE binding_key = ?1 AND state = 'pending' ORDER BY seq"
    ))?;
    let mut rows = statement.query([key])?;
    let (mut found, mut damaged) = (Vec::new(), Vec::new());
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(INBOX_ROWID)?;
        match decode_inbox(row) {
            Ok(stored) => found.push(stored),
            Err(error) if error.is_data_decode_error() => damaged.push(rowid),
            Err(error) => return Err(error),
        }
    }
    drop(rows);
    for rowid in damaged {
        conn.execute("DELETE FROM github_intake_inbox WHERE rowid = ?1", [rowid])?;
        note(
            diagnostics,
            GithubRowDiagnostic::INBOX_QUARANTINED,
            Some(key),
        );
    }
    let mut current = Vec::new();
    for stored in found {
        let told = stored.generation == request.expect.generation
            && stored.intake_thread == request.intake_thread;
        let author = match candidate_of(&stored.item.body) {
            _ if !told => None,
            None => Some(None),
            Some(candidate_id) => github_candidates::inbox_subject(conn, candidate_id)?
                .filter(|subject| {
                    subject.route_revision == stored.route_revision
                        && request
                            .repos
                            .iter()
                            .any(|repo| repo.eq_ignore_ascii_case(&subject.repo))
                })
                .map(|subject| Some(subject.author_login)),
        };
        match author {
            Some(author) => current.push((stored.item, author)),
            None => make_inbox_obsolete(conn, &stored.item.item_id, request.now_ns)?,
        }
    }
    Ok(current)
}

fn claim_in(
    conn: &Connection,
    request: &ClaimRequest,
    diagnostics: &mut Vec<GithubRowDiagnostic>,
) -> Result<GithubClaimOutcome, StorageError> {
    let key = request.expect.binding_key.as_str();
    let viewer_moved = request
        .viewer_fence
        .as_ref()
        .is_some_and(|fence| !fence.holds());
    if !fenced(conn, &request.expect, &request.intake_thread)? || viewer_moved {
        return Ok(GithubClaimOutcome::Stale);
    }
    github_candidates::prune(conn, key, request.now_ns)?;
    let candidates = pending_candidates(conn, request, diagnostics)?;
    let waiting = pending_inbox(conn, request, diagnostics)?;
    let poll = repaired_poll(conn, key, diagnostics)?;
    // A spent round holds back notices only: inbox items need no round.
    let round_open = poll.delivered < poll.round_seq;
    if !round_open && waiting.is_empty() {
        return Ok(GithubClaimOutcome::RoundSpent);
    }
    let cap = request.wakes_per_hour.min(GITHUB_WAKES_PER_HOUR_MAX) as usize;
    let used: Vec<i64> = conn
        .prepare(
            "SELECT claimed_at_ns FROM github_wake_slots \
             WHERE (binding_key = ?1 OR binding_key IS NULL) AND claimed_at_ns > ?2 \
             ORDER BY claimed_at_ns",
        )?
        .query_map(
            params![key, request.now_ns.saturating_sub(HOUR_NS)],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?;
    if used.len() >= cap {
        let freeing = used.get(used.len() - cap).copied();
        return Ok(GithubClaimOutcome::WakeCap {
            next_free_at_ns: freeing.unwrap_or(request.now_ns).saturating_add(HOUR_NS),
        });
    }
    let names_me = request
        .ignore
        .iter()
        .chain(&request.blocked)
        .any(|entry| entry == "@me");
    if names_me && request.viewer_login.is_none() {
        return Ok(GithubClaimOutcome::Held);
    }
    let withheld = |author: Option<&str>| {
        github_author_withheld(
            author,
            &request.ignore,
            &request.blocked,
            request.viewer_login.as_deref(),
        )
    };
    let mut inbox = Vec::new();
    for (item, author) in waiting {
        if author.is_some_and(|author| withheld(author.as_deref())) {
            make_inbox_obsolete(conn, &item.item_id, request.now_ns)?;
        } else if inbox.len() < GITHUB_CLAIM_MAX {
            inbox.push(item);
        }
    }
    let mut notices = Vec::new();
    for stored in candidates.into_iter().filter(|_| round_open) {
        let listed = request
            .repos
            .iter()
            .any(|repo| repo.eq_ignore_ascii_case(&stored.notice.repo));
        if !listed || withheld(stored.author_login.as_deref()) {
            make_obsolete(conn, &stored.notice.notice_id, request.now_ns)?;
        } else if inbox.len() + notices.len() < GITHUB_CLAIM_MAX {
            notices.push(stored.notice);
        }
    }
    if notices.is_empty() && inbox.is_empty() {
        return Ok(if round_open {
            GithubClaimOutcome::Empty
        } else {
            GithubClaimOutcome::RoundSpent
        });
    }
    let claim_id = random_id(CLAIM_PREFIX)?;
    insert_slot(
        conn,
        &claim_id,
        Some(key),
        &request.run_id,
        poll.round_seq,
        request.now_ns,
    )?;
    Ok(GithubClaimOutcome::Claimed {
        claim_id,
        round_seq: (!notices.is_empty()).then_some(poll.round_seq),
        notices,
        inbox,
    })
}

/// Whether a claimed inbox item still waits (`true`) or was already delivered (`false`).
/// Anything else, or a candidate that moved on since the claim, is a conflict.
fn claimed_inbox_waits(
    conn: &Connection,
    claim: &GithubNoticeClaim,
    item: &GithubInboxItem,
) -> Result<bool, StorageError> {
    let found = conn
        .query_row(
            "SELECT state, route_revision FROM github_intake_inbox \
             WHERE item_id = ?1 AND binding_key = ?2 AND generation = ?3 \
               AND intake_thread = ?4",
            params![
                item.item_id,
                claim.expect.binding_key,
                claim.expect.generation,
                claim.intake_thread
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1).unwrap_or_default(),
                ))
            },
        )
        .optional()?;
    match found {
        Some((state, _)) if state == "delivered" => Ok(false),
        Some((state, revision)) if state == "pending" => {
            let current = match candidate_of(&item.body) {
                None => true,
                Some(candidate_id) => github_candidates::inbox_subject(conn, candidate_id)?
                    .is_some_and(|subject| u64::try_from(revision) == Ok(subject.route_revision)),
            };
            current
                .then_some(true)
                .ok_or_else(|| conflict("stale_inbox"))
        }
        _ => Err(conflict("stale_inbox")),
    }
}

/// Commits the snapshot that holds the notices and inbox items, their receipts, their
/// delivered state and, with notices, the round token together. `None` when all of it was
/// adopted before.
pub(crate) fn accept(
    conn: &Connection,
    claim: &GithubNoticeClaim,
    write: SnapshotWrite,
    now_ns: i64,
) -> Result<Option<SnapshotReceipt>, StorageError> {
    let tx = immediate(conn)?;
    let record = &write.record;
    if record.run_id != claim.run_id
        || record.parent_run_id.is_some()
        || (claim.notices.is_empty() && claim.inbox.is_empty())
        || claim.round_seq.is_some() == claim.notices.is_empty()
    {
        return Err(conflict("snapshot_destination_mismatch"));
    }
    if !fenced(&tx, &claim.expect, &claim.intake_thread)? {
        return Err(conflict("stale_generation"));
    }
    if claim
        .viewer_fence
        .as_ref()
        .is_some_and(|fence| !fence.holds())
    {
        return Err(conflict("stale_viewer"));
    }
    let key = claim.expect.binding_key.as_str();
    let mut missing = Vec::new();
    for notice in &claim.notices {
        let stored = notice_row(&tx, &notice.notice_id)?
            .and_then(|(_, stored, _)| stored)
            .filter(|stored| {
                stored.same_item(key, claim.expect.generation, notice)
                    && stored.intake_thread == claim.intake_thread
            });
        match stored.as_ref().map(|stored| stored.state.as_str()) {
            Some("pending") => missing.push(notice),
            Some("adopted") => {}
            _ => return Err(conflict("stale_notice")),
        }
    }
    let mut waiting = Vec::new();
    for item in &claim.inbox {
        if claimed_inbox_waits(&tx, claim, item)? {
            waiting.push(item);
        }
    }
    if missing.is_empty() && waiting.is_empty() {
        return Ok(None);
    }
    // A batch is adopted whole: the snapshot written here holds everything of the claim.
    if missing.len() != claim.notices.len() || waiting.len() != claim.inbox.len() {
        return Err(conflict("stale_notice"));
    }
    let token = match claim.round_seq {
        Some(round_seq) => {
            let poll = read_poll(&tx, key)?.map_err(|_| conflict("round_spent"))?;
            if poll.delivered >= round_seq || round_seq > poll.round_seq {
                return Err(conflict("round_spent"));
            }
            Some(PollState {
                delivered: round_seq,
                ..poll
            })
        }
        None => None,
    };
    let snapshot =
        crate::repo::thread_index::stage_snapshot(&tx, &write).map_err(StorageError::from)?;
    let receipt = |prompt_id: String, provenance| HostInputReceipt {
        prompt_id,
        run_id: record.run_id.clone(),
        root_run_id: record.run_id.clone(),
        text: String::new(),
        status: HostInputStatus::Delivered,
        reason: None,
        accepted_at_ns: now_ns,
        status_at_ns: now_ns,
        evidence_id: None,
        provenance,
    };
    for notice in missing {
        let receipt = receipt(
            format!("{GITHUB_NOTICE_RECEIPT_PREFIX}{}", notice.notice_id),
            HostInputProvenance::GithubNotice {
                notification_id: notice.notice_id.clone(),
                destination_thread_id: claim.intake_thread.clone(),
            },
        );
        crate::repo::host_input_receipt::insert(&tx, &receipt)?;
        tx.execute(
            "UPDATE github_notices SET state = 'adopted', receipt_prompt_id = ?2, \
             state_at_ns = ?3 WHERE notice_id = ?1 AND state = 'pending'",
            params![notice.notice_id, receipt.prompt_id, now_ns],
        )?;
    }
    for item in waiting {
        let receipt = receipt(
            format!("{GITHUB_INBOX_RECEIPT_PREFIX}{}", item.item_id),
            HostInputProvenance::GithubInbox {
                item_id: item.item_id.clone(),
                destination_thread_id: claim.intake_thread.clone(),
            },
        );
        crate::repo::host_input_receipt::insert(&tx, &receipt)?;
        tx.execute(
            "UPDATE github_intake_inbox SET state = 'delivered', receipt_prompt_id = ?2, \
             text = NULL, state_at_ns = ?3 WHERE item_id = ?1 AND state = 'pending'",
            params![item.item_id, receipt.prompt_id, now_ns],
        )?;
    }
    if let Some(poll) = token {
        write_poll(&tx, key, poll)?;
    }
    tx.commit()?;
    Ok(Some(snapshot))
}

/// Which of `ids` are adopted: after a lost acknowledgement, that the adoption committed.
pub(crate) fn adopted_ids(conn: &Connection, ids: &[String]) -> Result<Vec<String>, StorageError> {
    let json = serde_json::Value::from(ids.to_vec()).to_string();
    let mut statement = conn.prepare(
        "SELECT notice_id FROM github_notices \
         WHERE state = 'adopted' AND notice_id IN (SELECT value FROM json_each(?1))",
    )?;
    Ok(statement
        .query_map([json], |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}

/// Which of the inbox items `ids` are delivered.
pub(crate) fn delivered_inbox_ids(
    conn: &Connection,
    ids: &[String],
) -> Result<Vec<String>, StorageError> {
    let json = serde_json::Value::from(ids.to_vec()).to_string();
    let mut statement = conn.prepare(
        "SELECT item_id FROM github_intake_inbox \
         WHERE state = 'delivered' AND item_id IN (SELECT value FROM json_each(?1))",
    )?;
    Ok(statement
        .query_map([json], |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn pending_destinations(
    conn: &Connection,
    after: &str,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT intake_thread FROM (\
             SELECT intake_thread FROM github_notices WHERE state = 'pending' \
             UNION SELECT intake_thread FROM github_intake_inbox WHERE state = 'pending') \
         WHERE typeof(intake_thread) = 'text' AND intake_thread > ?1 \
           AND intake_thread NOT IN (SELECT thread_id FROM thread_tombstones) \
         ORDER BY intake_thread",
    )?;
    let mut rows = statement.query([after])?;
    let mut found = Vec::new();
    while found.len() < 20 {
        let Some(row) = rows.next()? else { break };
        // Text that is not UTF-8 names no thread, and must not hide the other destinations.
        if let Ok(thread) = row.get(0) {
            found.push(thread);
        }
    }
    Ok(found)
}

pub(crate) fn delivery_pending(conn: &Connection, thread: &str) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT ?1 NOT IN (SELECT thread_id FROM thread_tombstones) AND (\
           EXISTS(SELECT 1 FROM github_notices WHERE intake_thread = ?1 AND state = 'pending') \
           OR EXISTS(SELECT 1 FROM github_intake_inbox \
                     WHERE intake_thread = ?1 AND state = 'pending'))",
        [thread],
        |row| row.get(0),
    )?)
}

/// An observed removal or a new generation of a binding: what was read for the old one is
/// dropped. Wake slots are never removed here.
pub(crate) fn drop_binding(conn: &Connection, key: &str) -> Result<usize, StorageError> {
    let notices = conn.execute(
        "DELETE FROM github_notices WHERE binding_key = ?1 AND state = 'pending'",
        [key],
    )?;
    let scans = conn.execute(
        "DELETE FROM github_scan_state WHERE binding_key = ?1",
        [key],
    )?;
    Ok(notices + scans)
}

/// A new generation: what waits for an earlier one is dropped with it, so it does not count
/// against the new one's instructions.
pub(crate) fn drop_other_generation_inbox(
    conn: &Connection,
    key: &str,
    generation: u64,
) -> Result<usize, StorageError> {
    Ok(conn.execute(
        "DELETE FROM github_intake_inbox \
         WHERE binding_key = ?1 AND state = 'pending' AND generation IS NOT ?2",
        params![key, generation],
    )?)
}

/// Drops what was read for the repositories a usable binding no longer lists.
pub(crate) fn drop_unlisted_repos(
    conn: &Connection,
    key: &str,
    repos: &[String],
) -> Result<usize, StorageError> {
    let listed: Vec<String> = repos.iter().map(|repo| repo.to_ascii_lowercase()).collect();
    let listed = serde_json::Value::from(listed).to_string();
    let notices = conn.execute(
        "DELETE FROM github_notices WHERE binding_key = ?1 AND state = 'pending' \
         AND repo NOT IN (SELECT value FROM json_each(?2))",
        params![key, listed],
    )?;
    let scans = conn.execute(
        "DELETE FROM github_scan_state WHERE binding_key = ?1 \
         AND repo NOT IN (SELECT value FROM json_each(?2))",
        params![key, listed],
    )?;
    Ok(notices + scans)
}
