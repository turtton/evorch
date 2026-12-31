//! SQL of the lane ledger (see [`crate::lanes`] for the contract).

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::StorageError;
use crate::entity::SecretGuard;
use crate::error::{LaneConflictReason, LaneCursorError};
use crate::lanes::{
    LANE_ID_MAX_BYTES, LANE_LIST_SNAPSHOTS_MAX, LANE_LIST_SNAPSHOTS_PER_LEAD,
    LANE_OBJECTIVE_PREVIEW_MAX_BYTES, LANE_REPORTS_PAGE_MAX, LANE_START_SEED_MAX_BYTES, LaneBrief,
    LaneCreation, LaneListItem, LaneListPage, LaneListRequest, LanePolicy, LaneRecord, LaneReport,
    LaneReportAppended, LaneReportInput, LaneReportProducer, LaneScope, LaneStatus, LaneUpdate,
    LatestReportUnreadable, NewLane, UnreadableLanes,
};
use crate::repo::cloud_environments::{self, NewCloudBinding};
use event_bus::{
    LANE_LIST_PAGE_MAX, LANE_LIST_PAGE_MAX_BYTES, LaneValidationError, LaneValidationKind,
};

/// A lane is visible while its thread is not tombstoned.
pub(crate) const LIVE: &str = "thread_id NOT IN (SELECT thread_id FROM thread_tombstones)";

/// The default listing leaves out a lane whose close currently stands; `include_closed`
/// (bound as `?4` in both first-page statements) lists every managed lane. It is part of
/// the `WHERE`, before the order and the `LIMIT`/snapshot numbering, never applied after them.
const OPEN_OR_ALL: &str = "(?4 OR current_close_id IS NULL)";

const COLUMNS: &str = "lane_id, thread_id, origin_thread_id, origin_run_id, creation_key, scope, \
    lead_thread_id, policy, management_revision, brief_json, brief_revision, start_seed, \
    root_run_id, generation, latest_report_seq, created_at_ns, updated_at_ns, last_activity_at_ns, start_blocked_reason, detached_since_management_revision";

const REPORT_COLUMNS: &str = "lane_id, report_seq, status, summary, artifact_refs_json, \
    needs_human, question_refs_json, reason_code, producer, management_revision, brief_revision, \
    created_at_ns, artifact_revision_json, failure_episode";

fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

fn invalid(field: &'static str, kind: LaneValidationKind) -> StorageError {
    StorageError::LaneInvalid(LaneValidationError::new(field, kind))
}

fn check_id(field: &'static str, value: &str) -> Result<(), StorageError> {
    if value.trim().is_empty() {
        return Err(invalid(field, LaneValidationKind::Empty));
    }
    if value.len() > LANE_ID_MAX_BYTES {
        return Err(invalid(
            field,
            LaneValidationKind::TooLarge {
                max: LANE_ID_MAX_BYTES,
                actual: value.len(),
            },
        ));
    }
    Ok(())
}

fn guard_texts(
    entity: &'static str,
    texts: impl IntoIterator<Item = (&'static str, impl AsRef<str>)>,
) -> Result<(), StorageError> {
    let guard = SecretGuard::from_env();
    texts
        .into_iter()
        .try_for_each(|(field, text)| guard.check_text(entity, field, text.as_ref()))
}

fn to_i64(value: u64, what: &'static str) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::OutOfRange(what))
}

fn hash_hex(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.len().to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

pub(crate) fn bump_revision(tx: &Transaction<'_>) -> Result<u64, StorageError> {
    let revision: i64 = tx.query_row(
        "UPDATE lane_state SET revision = revision + 1 WHERE id = 1 RETURNING revision",
        [],
        |row| row.get(0),
    )?;
    u64::try_from(revision).map_err(|_| StorageError::OutOfRange("lane ledger revision"))
}

fn ledger_revision(conn: &Connection) -> Result<u64, StorageError> {
    let revision: i64 =
        conn.query_row("SELECT revision FROM lane_state WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    u64::try_from(revision).map_err(|_| StorageError::OutOfRange("lane ledger revision"))
}

fn column_error(index: usize, name: &'static str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        rusqlite::types::Type::Text,
        format!("unknown lane {name}").into(),
    )
}

fn count(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

pub(crate) fn projection_lanes(
    conn: &Connection,
    ids: &str,
) -> Result<(Vec<LaneRecord>, bool), StorageError> {
    let mut query = conn.prepare_cached(&format!("SELECT {COLUMNS},(management_projection_revision<management_revision) FROM lanes WHERE thread_id IN (SELECT value FROM json_each(?1)) AND {LIVE}"))?;
    let mut lanes = Vec::new();
    let mut pending = false;
    for row in query.query_map([ids], |row| Ok((from_row(row)?, row.get::<_, bool>(20)?)))? {
        let (lane, waiting) = row?;
        lanes.push(lane);
        pending |= waiting;
    }
    Ok((lanes, pending))
}

fn from_row(row: &Row<'_>) -> rusqlite::Result<LaneRecord> {
    record_at(row, 0)
}

/// Decodes the [`COLUMNS`] of a lane that start at column `offset` of the row.
fn record_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<LaneRecord> {
    let at = |index: usize| index + offset;
    let scope: String = row.get(at(5))?;
    let policy_label: String = row.get(at(7))?;
    let policy = LanePolicy::parse(&policy_label).ok_or_else(|| column_error(at(7), "policy"))?;
    let brief_json: String = row.get(at(9))?;
    let mut brief: LaneBrief = serde_json::from_str(&brief_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            at(9),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    // The brief shows the policy the lane has now, not the one it was created with.
    brief.report_policy = policy;
    Ok(LaneRecord {
        lane_id: row.get(at(0))?,
        thread_id: row.get(at(1))?,
        origin_thread_id: row.get(at(2))?,
        origin_run_id: row.get(at(3))?,
        creation_key: row.get(at(4))?,
        scope: LaneScope::parse(&scope).ok_or_else(|| column_error(at(5), "scope"))?,
        lead_thread_id: row.get(at(6))?,
        policy,
        management_revision: count(row, at(8))?,
        brief,
        brief_revision: count(row, at(10))?,
        start_seed: row.get(at(11))?,
        root_run_id: row.get(at(12))?,
        generation: count(row, at(13))?,
        latest_report_seq: count(row, at(14))?,
        created_at_ns: row.get(at(15))?,
        updated_at_ns: row.get(at(16))?,
        last_activity_at_ns: row.get(at(17))?,
        start_blocked_reason: row.get(at(18))?,
        detached_since_management_revision: row.get(at(19))?,
    })
}

fn json_list<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<Vec<T>> {
    let text: String = row.get(index)?;
    serde_json::from_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn report_from_row(row: &Row<'_>) -> rusqlite::Result<LaneReport> {
    let status: String = row.get(2)?;
    let producer: String = row.get(8)?;
    Ok(LaneReport {
        artifact_revision: row
            .get::<_, Option<String>>(12)?
            .map(|s| {
                serde_json::from_str(&s).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        12,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })
            })
            .transpose()?,
        failure_episode: row.get(13)?,
        lane_id: row.get(0)?,
        report_seq: count(row, 1)?,
        status: LaneStatus::parse(&status).ok_or_else(|| column_error(2, "status"))?,
        summary: row.get(3)?,
        artifact_refs: json_list(row, 4)?,
        needs_human: row.get::<_, i64>(5)? != 0,
        question_refs: json_list(row, 6)?,
        reason_code: row.get(7)?,
        producer: LaneReportProducer::parse(&producer)
            .ok_or_else(|| column_error(8, "producer"))?,
        management_revision: count(row, 9)?,
        brief_revision: count(row, 10)?,
        created_at_ns: row.get(11)?,
    })
}

pub(crate) fn get(conn: &Connection, lane_id: &str) -> Result<Option<LaneRecord>, StorageError> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM lanes WHERE lane_id = ?1 AND {LIVE}"),
            [lane_id],
            from_row,
        )
        .optional()?)
}

/// The thread of every live lane opened from `origin_thread_id`, in lane ID order: whoever
/// manages it now, closed or detached, since the origin does not change.
pub(crate) fn live_thread_ids_opened_from(
    conn: &Connection,
    origin_thread_id: &str,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT thread_id FROM lanes WHERE origin_thread_id = ?1 AND {LIVE} ORDER BY lane_id"
    ))?;
    statement
        .query_map([origin_thread_id], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// The thread of every live lane, in lane ID order.
pub(crate) fn live_thread_ids(conn: &Connection) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT thread_id FROM lanes WHERE {LIVE} ORDER BY lane_id"
    ))?;
    statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Every live lane that a lead manages now, as `(lane_id, lead_thread_id)` in lane ID order.
pub(crate) fn managed_lane_leads(conn: &Connection) -> Result<Vec<(String, String)>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT lane_id, lead_thread_id FROM lanes WHERE lead_thread_id IS NOT NULL AND {LIVE} \
         ORDER BY lane_id"
    ))?;
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Internal live membership scan; unlike lane_list it creates no cursor snapshot.
pub(crate) fn managed_lanes(
    conn: &Connection,
    lead: &str,
) -> Result<Vec<LaneRecord>, StorageError> {
    let mut statement = conn.prepare(&managed_sql())?;
    statement
        .query_map([lead], from_row)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn managed_sql() -> String {
    format!("SELECT {COLUMNS} FROM lanes WHERE lead_thread_id = ?1 AND {LIVE} ORDER BY lane_id")
}

/// [`managed_lanes`] that names a row that does not decode instead of failing on it.
pub(crate) fn managed_lanes_lenient(
    conn: &Connection,
    lead: &str,
) -> Result<(Vec<LaneRecord>, UnreadableLanes), StorageError> {
    records_lenient(&mut conn.prepare(&managed_sql())?, [lead], usize::MAX)
}

/// Reads the rows of `statement` up to `limit` decoded lanes; a row whose decoding fails with
/// a data decode error is left out and noted, any other error is returned.
fn records_lenient(
    statement: &mut rusqlite::Statement<'_>,
    params: impl rusqlite::Params,
    limit: usize,
) -> Result<(Vec<LaneRecord>, UnreadableLanes), StorageError> {
    let mut rows = statement.query(params)?;
    let mut lanes = Vec::new();
    let mut unreadable = UnreadableLanes::default();
    while lanes.len() < limit
        && let Some(row) = rows.next()?
    {
        match from_row(row) {
            Ok(lane) => lanes.push(lane),
            Err(error) => {
                let error = StorageError::from(error);
                if !error.is_data_decode_error() {
                    return Err(error);
                }
                unreadable.note(list_key(row, LANE_ID_COL, ACTIVITY_COL).1.as_deref());
            }
        }
    }
    Ok((lanes, unreadable))
}

/// Membership, current close and latest report of every lane `lead` manages. The caller
/// runs this as one writer job, so the three facts describe the same ledger state. A
/// close (`lead_closed`, `human_closed`, `discarded`) stands until a later input, report
/// or brief/management change clears it. A lane whose row does not decode has no entry and is
/// named in the returned warning, so it cannot stop the others from being read.
pub(crate) fn collection_view(
    conn: &Connection,
    lead: &str,
) -> Result<(Vec<crate::lanes::LaneCollectionEntry>, UnreadableLanes), StorageError> {
    let (lanes, unreadable) = managed_lanes_lenient(conn, lead)?;
    let entries = lanes
        .into_iter()
        .map(|lane| {
            let closed: bool = conn.query_row(
                "SELECT current_close_id IS NOT NULL FROM lanes WHERE lane_id = ?1",
                [&lane.lane_id],
                |row| row.get(0),
            )?;
            let latest_report = current_report_isolated(conn, &lane)?.ok().flatten();
            Ok(crate::lanes::LaneCollectionEntry {
                lane_id: lane.lane_id,
                management_revision: lane.management_revision,
                brief_revision: lane.brief_revision,
                closed,
                latest_report,
            })
        })
        .collect::<Result<_, StorageError>>()?;
    Ok((entries, unreadable))
}

/// The lead of the lane's most recent reattach or move (NULL when it never had either), from the
/// management receipts. Correlated with the `lanes` row of the enclosing query.
const LAST_ASSIGNED_LEAD: &str = "SELECT json_extract(r.request_json, \
        '$.action.payload.lead_thread_id') FROM lane_management_receipts r \
     WHERE r.lane_id = lanes.lane_id \
       AND json_extract(r.request_json, '$.action.type') IN ('reattach', 'move') \
     ORDER BY r.created_at_ns DESC, r.rowid DESC LIMIT 1";

/// The leads that find `lane_id` again once it is detached: its origin thread and the lead of
/// its latest reattach (see [`detached_lanes_for`]).
pub(crate) fn lane_finders(conn: &Connection, lane_id: &str) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT origin_thread_id, ({LAST_ASSIGNED_LEAD}) FROM lanes WHERE lane_id = ?1"
    ))?;
    let row: Option<(String, Option<String>)> = statement
        .query_row([lane_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    Ok(row
        .into_iter()
        .flat_map(|(origin, last)| std::iter::once(origin).chain(last))
        .collect())
}

/// Detached lanes `lead` can find again: opened from it, or last managed by it. The last
/// lead is the target of the lane's most recent reattach receipt (a detach clears
/// `lead_thread_id`, so the ledger row alone no longer names it).
pub(crate) fn detached_lanes_for(
    conn: &Connection,
    lead: &str,
) -> Result<Vec<LaneRecord>, StorageError> {
    let mut statement = conn.prepare(&detached_sql())?;
    statement
        .query_map([lead], from_row)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn detached_sql() -> String {
    format!(
        "SELECT {COLUMNS} FROM lanes WHERE lead_thread_id IS NULL AND {LIVE} AND \
         (origin_thread_id = ?1 OR ?1 = ({LAST_ASSIGNED_LEAD})) ORDER BY lane_id"
    )
}

/// [`detached_lanes_for`] that names a row that does not decode instead of failing on it.
pub(crate) fn detached_lanes_for_lenient(
    conn: &Connection,
    lead: &str,
) -> Result<(Vec<LaneRecord>, UnreadableLanes), StorageError> {
    records_lenient(&mut conn.prepare(&detached_sql())?, [lead], usize::MAX)
}

/// Identity lookup deliberately ignores current lead/policy: detached intents
/// still own their original creation key.
pub(crate) fn get_by_creation_key(
    conn: &Connection,
    origin_thread_id: &str,
    creation_key: &str,
) -> Result<Option<LaneRecord>, StorageError> {
    let id: Option<String> = conn
        .query_row(
            "SELECT lane_id FROM lanes WHERE origin_thread_id = ?1 AND creation_key = ?2",
            params![origin_thread_id, creation_key],
            |row| row.get(0),
        )
        .optional()?;
    id.map(|id| get(conn, &id)).transpose().map(Option::flatten)
}

pub(crate) fn get_by_thread(
    conn: &Connection,
    thread_id: &str,
) -> Result<Option<LaneRecord>, StorageError> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM lanes WHERE thread_id = ?1 AND {LIVE}"
        ))?
        .query_row([thread_id], from_row)
        .optional()?)
}

fn require(conn: &Connection, lane_id: &str) -> Result<LaneRecord, StorageError> {
    get(conn, lane_id)?.ok_or_else(|| StorageError::LaneNotFound {
        lane_id: lane_id.to_owned(),
    })
}

/// Lanes whose root never started, in lane ID order: creation intents a crash left.
pub(crate) fn unstarted(conn: &Connection, limit: usize) -> Result<Vec<LaneRecord>, StorageError> {
    unstarted_excluding(conn, limit, &std::collections::BTreeSet::new())
}

pub(crate) fn unstarted_excluding(
    conn: &Connection,
    limit: usize,
    excluded_runs: &std::collections::BTreeSet<String>,
) -> Result<Vec<LaneRecord>, StorageError> {
    let limit = i64::try_from(scan_limit(limit)).unwrap_or(200);
    let excluded = excluded_json(excluded_runs);
    let mut statement = conn.prepare(&format!("{} LIMIT ?2", unstarted_sql("")))?;
    Ok(statement
        .query_map(params![excluded, limit], from_row)?
        .collect::<Result<_, _>>()?)
}

/// [`unstarted_excluding`] that names a row that does not decode instead of failing on it.
/// Neither such a row nor a lane of `skipped_lanes` uses up `limit`, so they cannot hide the
/// lanes ordered after them.
pub(crate) fn unstarted_excluding_lenient(
    conn: &Connection,
    limit: usize,
    excluded_runs: &std::collections::BTreeSet<String>,
    skipped_lanes: &std::collections::BTreeSet<String>,
) -> Result<(Vec<LaneRecord>, UnreadableLanes), StorageError> {
    records_lenient(
        &mut conn.prepare(&unstarted_sql(
            "AND lane_id NOT IN (SELECT value FROM json_each(?2))",
        ))?,
        [excluded_json(excluded_runs), excluded_json(skipped_lanes)],
        scan_limit(limit),
    )
}

/// The plain columns of a live lane, readable when the rest of its row is not: enough to
/// deliver a notice about the lane.
pub(crate) struct LaneHeader {
    pub(crate) thread_id: String,
    pub(crate) management_revision: u64,
    pub(crate) root_run_id: Option<String>,
    pub(crate) generation: u64,
    pub(crate) lead_thread_id: Option<String>,
}

pub(crate) fn header(conn: &Connection, lane_id: &str) -> Result<Option<LaneHeader>, StorageError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT thread_id, management_revision, root_run_id, generation, lead_thread_id \
                 FROM lanes WHERE lane_id = ?1 AND {LIVE}"
            ),
            [lane_id],
            |row| {
                Ok(LaneHeader {
                    thread_id: row.get(0)?,
                    management_revision: count(row, 1)?,
                    root_run_id: row.get(2)?,
                    generation: count(row, 3)?,
                    lead_thread_id: row.get(4)?,
                })
            },
        )
        .optional()?)
}

/// An unstarted lane whose row does not decode, with the lead that manages it.
pub(crate) struct UnreadableUnstarted {
    pub(crate) lane_id: String,
    pub(crate) thread_id: String,
    pub(crate) lead_thread_id: String,
    pub(crate) management_revision: u64,
}

/// Every unstarted lane whose row does not decode but whose ID and managing lead can still be
/// told from their own columns. A lane without a lead, or whose ID may not be named, is left
/// out: there is nobody it can safely be reported to.
pub(crate) fn unreadable_unstarted(
    conn: &Connection,
    excluded_runs: &std::collections::BTreeSet<String>,
) -> Result<Vec<UnreadableUnstarted>, StorageError> {
    let mut statement = conn.prepare(&unstarted_sql(""))?;
    let mut rows = statement.query([excluded_json(excluded_runs)])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let Err(error) = from_row(row) else {
            continue;
        };
        let error = StorageError::from(error);
        if !error.is_data_decode_error() {
            return Err(error);
        }
        let (Ok(lane_id), Ok(thread_id), Ok(Some(lead_thread_id)), Ok(revision), Ok(policy)) = (
            row.get::<_, String>("lane_id"),
            row.get::<_, String>("thread_id"),
            row.get::<_, Option<String>>("lead_thread_id"),
            row.get::<_, i64>("management_revision"),
            row.get::<_, String>("policy"),
        ) else {
            continue;
        };
        if let Ok(management_revision) = u64::try_from(revision)
            && policy != event_bus::LanePolicy::Detached.as_str()
            && crate::lanes::lane_id_is_nameable(&lane_id)
        {
            found.push(UnreadableUnstarted {
                lane_id,
                thread_id,
                lead_thread_id,
                management_revision,
            });
        }
    }
    Ok(found)
}

fn scan_limit(limit: usize) -> usize {
    limit.clamp(1, 200)
}

fn excluded_json(excluded_runs: &std::collections::BTreeSet<String>) -> String {
    serde_json::Value::from_iter(excluded_runs.iter().cloned()).to_string()
}

/// `?1` is the JSON array of excluded run IDs. A seed that is not JSON matches none of them
/// (`json_extract` alone would fail the whole query on it). `filter` is a further condition.
fn unstarted_sql(filter: &str) -> String {
    format!(
        "SELECT {COLUMNS} FROM lanes WHERE generation = 0 AND start_blocked_reason IS NULL AND NOT EXISTS (SELECT 1 FROM lane_handoffs h WHERE h.lane_id=lanes.lane_id AND h.state IN ('preparing','prepared')) AND {LIVE} \
         AND NOT EXISTS (SELECT 1 FROM json_each(?1) excluded WHERE excluded.value=lanes.root_run_id \
             OR excluded.value=CASE WHEN json_valid(lanes.start_seed) THEN json_extract(lanes.start_seed,'$.run_id') END) {filter} ORDER BY lane_id"
    )
}

/// Reads report rows one by one: a row whose stored value does not decode is not an error of
/// the read but a report that cannot be read: its sequence is added to `unreadable` (once,
/// however many reads find it) and logged. Any other failure, including a database or SQL
/// error, fails the read.
fn read_reports(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
    unreadable: &mut std::collections::BTreeSet<u64>,
    warning: &'static str,
) -> Result<Vec<LaneReport>, StorageError> {
    let mut statement = conn.prepare(sql)?;
    let mut reports = Vec::new();
    for row in statement.query_map(params, |row| Ok((count(row, 1)?, report_from_row(row))))? {
        let (seq, decoded) = row?;
        match decoded {
            Ok(report) => reports.push(report),
            Err(error) => {
                let error = StorageError::from(error);
                if !error.is_data_decode_error() {
                    return Err(error);
                }
                if unreadable.insert(seq) {
                    tracing::warn!(report_seq = seq, error = %error, "{warning}");
                }
            }
        }
    }
    Ok(reports)
}

pub(crate) fn reports(
    conn: &Connection,
    lane_id: &str,
    after_seq: u64,
    limit: usize,
) -> Result<crate::lanes::LaneReportPage, StorageError> {
    let limit = i64::try_from(limit.clamp(1, LANE_REPORTS_PAGE_MAX)).unwrap_or(1);
    let after = to_i64(after_seq, "report sequence")?;
    let mut unreadable = std::collections::BTreeSet::new();
    let reports = read_reports(
        conn,
        &format!(
            "SELECT {REPORT_COLUMNS} FROM lane_reports WHERE lane_id = ?1 AND report_seq > ?2 \
             AND lane_id IN (SELECT lane_id FROM lanes WHERE {LIVE}) \
             ORDER BY report_seq LIMIT ?3"
        ),
        &[&lane_id, &after, &limit],
        &mut unreadable,
        "lane report cannot be decoded; left out of the history page",
    )?;
    Ok(crate::lanes::LaneReportPage {
        reports,
        unreadable: unreadable.into_iter().collect(),
    })
}

/// The report with exactly this sequence. A row that does not decode is an error, and no other
/// report stands in for a missing one.
pub(crate) fn report_at(
    conn: &Connection,
    lane_id: &str,
    seq: u64,
) -> Result<Option<LaneReport>, StorageError> {
    let seq = to_i64(seq, "report sequence")?;
    Ok(conn
        .query_row(
            &format!(
                "SELECT {REPORT_COLUMNS} FROM lane_reports WHERE lane_id = ?1 AND report_seq = ?2 \
                 AND lane_id IN (SELECT lane_id FROM lanes WHERE {LIVE})"
            ),
            params![lane_id, seq],
            report_from_row,
        )
        .optional()?)
}

/// Counts the relation receipts of a lane and, apart, those it cannot classify.
pub(crate) const RELATION_EPOCH_SQL: &str = "SELECT \
     COUNT(*) FILTER (WHERE kind IN ('detach', 'reattach', 'move')), \
     COUNT(*) FILTER (WHERE kind IS NULL \
                        OR kind NOT IN ('detach', 'reattach', 'move', 'set_policy')) \
     FROM (SELECT CASE WHEN json_valid(request_json) THEN \
             CASE WHEN json_type(request_json, '$.action.type') = 'text' \
                  THEN json_extract(request_json, '$.action.type') END END AS kind \
           FROM lane_management_receipts WHERE lane_id = ?1)";

/// Which management relation the lane is in: 1 from its creation, and one more for every
/// detach, reattach and move it went through (each is recorded with its own receipt, in the
/// transaction that changed the lane).
///
/// A receipt that cannot be classified (its JSON is invalid, or its `action.type` is not one
/// of the four management actions) makes the epoch unknowable: it is a decode error, never an
/// under-count that would let an older relation's link look current. Adding a
/// `LaneManagementAction` variant means adding its discriminator here.
pub(crate) fn relation_epoch(conn: &Connection, lane_id: &str) -> Result<u64, StorageError> {
    let (relations, unreadable): (i64, i64) =
        conn.query_row(RELATION_EPOCH_SQL, [lane_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    if unreadable > 0 {
        return Err(StorageError::Serialization(
            "unreadable lane management receipt".into(),
        ));
    }
    Ok(u64::try_from(relations).unwrap_or(0) + 1)
}

/// Whether the lane's thread holds a durable Stop for the lane's current root and generation,
/// which only an explicit user resume clears. A Stop recorded for another root or generation
/// is an older incarnation's and does not count.
/// Whether the lane's current root is stopped, or its current execution ended by a confirmed
/// cancel: what keeps the lead's leaf `interrupted` until the user resumes it.
pub(crate) fn lane_root_ended(conn: &Connection, lane: &LaneRecord) -> Result<bool, StorageError> {
    Ok(lane_stopped(conn, lane)? || lane_root_cancelled(conn, lane)?)
}

/// Whether the execution that holds the lane root's resume intent has ended by cancellation.
/// The intent row belongs to one execution (its incarnation): a resumed root writes a new row,
/// so a cancel of an earlier execution stops counting the moment the new one is admitted. The
/// row says `active: false` with the reason `cancelled` only once the execution is retired (or
/// a queued admission was cancelled before it ran); the acceptance of a cancel of a running
/// execution leaves it active.
fn lane_root_cancelled(conn: &Connection, lane: &LaneRecord) -> Result<bool, StorageError> {
    let Some(root) = lane.root_run_id.as_deref() else {
        return Ok(false);
    };
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload FROM resume_intents WHERE run_id = ?1",
            [root],
            |row| row.get(0),
        )
        .optional()?;
    let Some(payload) = payload else {
        return Ok(false);
    };
    let value: serde_json::Value =
        serde_json::from_str(&payload).map_err(|e| StorageError::Serialization(e.to_string()))?;
    Ok(
        value.get("active").and_then(serde_json::Value::as_bool) == Some(false)
            && value.get("stop_reason").and_then(serde_json::Value::as_str) == Some("cancelled"),
    )
}

pub(crate) fn lane_stopped(conn: &Connection, lane: &LaneRecord) -> Result<bool, StorageError> {
    let Some(root) = lane.root_run_id.as_deref() else {
        return Ok(false);
    };
    let row: Option<(bool, Option<String>)> = conn
        .query_row(
            "SELECT stopped, owner_json FROM lane_delivery_destinations WHERE thread_id = ?1",
            [&lane.thread_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((true, Some(owner))) = row else {
        return Ok(false);
    };
    let owner: crate::lane_delivery::LaneDeliveryOwner =
        serde_json::from_str(&owner).map_err(|e| StorageError::Serialization(e.to_string()))?;
    Ok(owner.root_run_id == root && owner.generation == lane.generation)
}

pub(crate) fn latest_report(
    conn: &Connection,
    lane: &LaneRecord,
) -> Result<Option<LaneReport>, StorageError> {
    if lane.latest_report_seq == 0 {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            &format!(
                "SELECT {REPORT_COLUMNS} FROM lane_reports WHERE lane_id = ?1 AND report_seq = ?2"
            ),
            params![
                lane.lane_id,
                to_i64(lane.latest_report_seq, "report sequence")?
            ],
            report_from_row,
        )
        .optional()?)
}

/// The report every reader of a lane's present state uses: the physical latest report, except
/// a notice a human's explicit chat continuation already used up (see
/// [`dismissed_resume_report`]), which reads as no report at all. It never falls back to an
/// earlier report: history, the outbox and every sequence fence read the physical rows.
pub(crate) fn current_report(
    conn: &Connection,
    lane: &LaneRecord,
) -> Result<Option<LaneReport>, StorageError> {
    match latest_report(conn, lane)? {
        Some(report) if dismissed_resume_report(conn, &report)? => Ok(None),
        report => Ok(report),
    }
}

/// [`current_report`] at a per-lane isolation boundary (listings, collection view, attention,
/// inspect): a decode failure is `Ok(Err(..))` for this lane alone, logged; a database failure
/// still fails the whole read (see `StorageError::is_data_decode_error`).
pub(crate) fn current_report_isolated(
    conn: &Connection,
    lane: &LaneRecord,
) -> Result<Result<Option<LaneReport>, LatestReportUnreadable>, StorageError> {
    match current_report(conn, lane) {
        Ok(report) => Ok(Ok(report)),
        Err(e) if e.is_data_decode_error() => {
            tracing::warn!(
                lane_id = %lane.lane_id,
                report_seq = lane.latest_report_seq,
                error = %e,
                "lane latest report cannot be decoded; shown as unreadable"
            );
            Ok(Err(LatestReportUnreadable))
        }
        Err(e) => Err(e),
    }
}

/// Whether `report` is an `activated_claim_requires_chat_resume` failure notice of its own
/// recovery episode, and a human's explicit continuation of the lane chat already used it up.
/// Both ends must name each other: the report's episode, and that episode's report reference.
pub(crate) fn dismissed_resume_report(
    conn: &Connection,
    report: &LaneReport,
) -> Result<bool, StorageError> {
    let Some(episode) = &report.failure_episode else {
        return Ok(false);
    };
    if report.producer != event_bus::LaneReportProducer::Harness
        || report.status != event_bus::LaneStatus::Failed
        || report.reason_code.as_deref()
            != Some(crate::lane_delivery::ACTIVATED_CLAIM_REQUIRES_CHAT_RESUME)
    {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM lane_recovery_episodes WHERE episode_id = ?1 \
         AND notice_consumed = 1 AND failure_report_ref = ?2)",
        params![episode, format!("{}:{}", report.lane_id, report.report_seq)],
        |row| row.get(0),
    )?)
}

fn tombstone_threads(conn: &Connection, thread_ids: &[&str]) -> Result<(), StorageError> {
    for thread_id in thread_ids {
        let hit: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id = ?1)",
            [thread_id],
            |row| row.get(0),
        )?;
        if hit {
            return Err(StorageError::Tombstoned {
                run_id: None,
                thread_id: Some((*thread_id).to_owned()),
            });
        }
    }
    Ok(())
}

fn tombstone_check(
    conn: &Connection,
    thread_ids: &[&str],
    run_id: &str,
) -> Result<(), StorageError> {
    tombstone_threads(conn, thread_ids)?;
    let hit: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id = ?1)",
        [run_id],
        |row| row.get(0),
    )?;
    if hit {
        return Err(StorageError::Tombstoned {
            run_id: Some(run_id.to_owned()),
            thread_id: None,
        });
    }
    Ok(())
}

pub(crate) fn create(conn: &Connection, new: &NewLane) -> Result<LaneCreation, StorageError> {
    create_bound(conn, new, None)
}

/// [`create`] that also records the lane's cloud environment binding, in the same transaction.
pub(crate) fn create_bound(
    conn: &Connection,
    new: &NewLane,
    binding: Option<&NewCloudBinding>,
) -> Result<LaneCreation, StorageError> {
    let tx = immediate(conn)?;
    let creation = create_in(&tx, new)?;
    cloud_environments::bind_in(&tx, &creation, binding)?;
    tx.commit()?;
    Ok(creation)
}

/// [`create`] in the caller's open transaction, which the caller commits (or drops, which
/// leaves nothing of the lane behind).
pub(crate) fn create_in(tx: &Transaction<'_>, new: &NewLane) -> Result<LaneCreation, StorageError> {
    for (field, value) in [
        ("lane_id", &new.lane_id),
        ("thread_id", &new.thread_id),
        ("origin_thread_id", &new.origin_thread_id),
        ("origin_run_id", &new.origin_run_id),
        ("creation_key", &new.creation_key),
    ] {
        check_id(field, value)?;
    }
    new.brief.validate().map_err(StorageError::LaneInvalid)?;
    if new.start_seed.len() > LANE_START_SEED_MAX_BYTES {
        return Err(invalid(
            "start_seed",
            LaneValidationKind::TooLarge {
                max: LANE_START_SEED_MAX_BYTES,
                actual: new.start_seed.len(),
            },
        ));
    }
    guard_texts("lane_brief", new.brief.guarded_texts())?;
    guard_texts("lane", [("start_seed", new.start_seed.as_str())])?;
    guard_texts("lane", [("creation_key", new.creation_key.as_str())])?;
    let title = new
        .title
        .as_deref()
        .map(|title| secret_guard::SecretRedactor::from_env().redact(title).text);
    let policy = new.brief.report_policy;
    let lead = policy.is_managed().then(|| new.origin_thread_id.clone());
    let brief_json = serde_json::to_string(&new.brief)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let request_hash = hash_hex(&[&brief_json]);

    let existing: Option<(String, String)> = tx
        .query_row(
            "SELECT lane_id, request_hash FROM lanes WHERE origin_thread_id = ?1 AND creation_key = ?2",
            params![new.origin_thread_id, new.creation_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((lane_id, stored_hash)) = existing {
        if stored_hash != request_hash {
            return Err(StorageError::LaneConflict(
                LaneConflictReason::CreationKeyReused,
            ));
        }
        let lane = require(tx, &lane_id)?;
        return Ok(LaneCreation {
            lane,
            created: false,
        });
    }
    tombstone_check(
        tx,
        &[&new.thread_id, &new.origin_thread_id],
        &new.origin_run_id,
    )?;
    let taken: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM lanes WHERE lane_id = ?1 OR thread_id = ?2)",
        params![new.lane_id, new.thread_id],
        |row| row.get(0),
    )?;
    if taken {
        return Err(StorageError::LaneConflict(
            LaneConflictReason::IdentityTaken,
        ));
    }
    // The project can list this lane by its root before the sidebar adopts
    // it. Carry the origin's project ID only when the stored roots agree.
    let written = tx.execute(
        "INSERT INTO threads (thread_id, project_id, project_root, title, chat_role, lineage_kind, \
            created_at_ns, updated_at_ns, source) \
         VALUES (?1, COALESCE(?2, (SELECT project_id FROM threads WHERE thread_id = ?6 \
             AND project_root = ?3)), ?3, ?4, 'Orchestrator', 'lane', ?5, ?5, 'runtime') \
         ON CONFLICT(thread_id) DO UPDATE SET lineage_kind = 'lane', \
            project_id = COALESCE(threads.project_id, ?2, \
                CASE WHEN threads.project_root IS NULL OR threads.project_root = excluded.project_root \
                    THEN excluded.project_id END), \
            project_root = COALESCE(threads.project_root, excluded.project_root), \
            title = COALESCE(threads.title, excluded.title), \
            chat_role = COALESCE(threads.chat_role, excluded.chat_role) \
         WHERE threads.lineage_kind IS NULL",
        params![
            new.thread_id,
            new.project_id,
            new.project_root,
            title,
            new.at_ns,
            new.origin_thread_id
        ],
    )?;
    if written == 0 {
        return Err(StorageError::LaneConflict(
            LaneConflictReason::ThreadNotLane,
        ));
    }
    tx.execute(
        "INSERT INTO lanes (lane_id, thread_id, origin_thread_id, origin_run_id, creation_key, \
            request_hash, scope, lead_thread_id, policy, management_revision, brief_json, \
            brief_revision, start_seed, created_at_ns, updated_at_ns, last_activity_at_ns) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'lane', ?7, ?8, 1, ?9, 1, ?10, ?11, ?11, ?11)",
        params![
            new.lane_id,
            new.thread_id,
            new.origin_thread_id,
            new.origin_run_id,
            new.creation_key,
            request_hash,
            lead,
            policy.as_str(),
            brief_json,
            new.start_seed,
            new.at_ns,
        ],
    )?;
    bump_revision(tx)?;
    let lane = require(tx, &new.lane_id)?;
    Ok(LaneCreation {
        lane,
        created: true,
    })
}

/// Records that the root run started (or restarted): the generation moves from
/// `expected_generation` to the next one and the root run becomes `root_run_id`.
pub(crate) fn start_run(
    conn: &Connection,
    lane_id: &str,
    expected_generation: u64,
    root_run_id: &str,
    at_ns: i64,
) -> Result<LaneRecord, StorageError> {
    check_id("root_run_id", root_run_id)?;
    let tx = immediate(conn)?;
    let lane = require(&tx, lane_id)?;
    if lane.start_blocked_reason.is_some() {
        return Err(StorageError::LaneConflict(LaneConflictReason::StartBlocked));
    }
    if lane.generation != expected_generation {
        return Err(StorageError::StaleRevision {
            kind: "generation",
            expected: expected_generation,
            current: lane.generation,
        });
    }
    tx.execute(
        "UPDATE lanes SET generation = generation + 1, root_run_id = ?2, \
            updated_at_ns = max(updated_at_ns, ?3), \
            last_activity_at_ns = max(last_activity_at_ns, ?3) WHERE lane_id = ?1",
        params![lane_id, root_run_id, at_ns],
    )?;
    tx.execute("UPDATE lane_handoffs SET state='started',failure=NULL WHERE lane_id=?1 AND state IN ('committed','recoverable_start_failure')",[lane_id])?;
    bump_revision(&tx)?;
    let lane = require(&tx, lane_id)?;
    tx.commit()?;
    Ok(lane)
}

/// Longest stored `start_blocked_reason`, independent of the report summary limit.
const START_BLOCKED_REASON_MAX_BYTES: usize = 1024;

/// Permanently exclude a never-started intent from automatic recovery.
pub(crate) fn block_start(
    conn: &Connection,
    lane_id: &str,
    reason: &str,
    at_ns: i64,
) -> Result<LaneUpdate, StorageError> {
    if reason.trim().is_empty() {
        return Err(invalid("start_blocked_reason", LaneValidationKind::Empty));
    }
    if reason.len() > START_BLOCKED_REASON_MAX_BYTES {
        return Err(invalid(
            "start_blocked_reason",
            LaneValidationKind::TooLarge {
                max: START_BLOCKED_REASON_MAX_BYTES,
                actual: reason.len(),
            },
        ));
    }
    guard_texts("lane startup", [("start_blocked_reason", reason)])?;
    let tx = immediate(conn)?;
    let lane = require(&tx, lane_id)?;
    // The first reason wins, except that an operator stop (resumable) hardens into a
    // cancellation or a failure (permanent); the reverse never loosens anything.
    let hardens = lane.is_operator_stopped() && reason != crate::lanes::LANE_START_OPERATOR_STOP;
    if lane.is_started() || (lane.start_blocked_reason.is_some() && !hardens) {
        return Ok(LaneUpdate {
            lane,
            changed: false,
        });
    }
    tx.execute(
        "UPDATE lanes SET start_blocked_reason = ?2, updated_at_ns = max(updated_at_ns, ?3) WHERE lane_id = ?1",
        params![lane_id, reason, at_ns],
    )?;
    if reason != crate::lanes::LANE_START_OPERATOR_STOP {
        crate::repo::federation::start_failed(&tx, lane_id, reason, false, at_ns)?;
    }
    bump_revision(&tx)?;
    let lane = require(&tx, lane_id)?;
    tx.commit()?;
    Ok(LaneUpdate {
        lane,
        changed: true,
    })
}

/// Lets an operator-stopped, never-started intent be recovered and started again.
/// A started lane or an unblocked intent is unchanged; an intent blocked for another
/// reason (cancelled, locally failed) stays blocked.
pub(crate) fn resume_start(
    conn: &Connection,
    lane_id: &str,
    at_ns: i64,
) -> Result<LaneUpdate, StorageError> {
    let tx = immediate(conn)?;
    let lane = require(&tx, lane_id)?;
    if lane.is_started() || lane.start_blocked_reason.is_none() {
        return Ok(LaneUpdate {
            lane,
            changed: false,
        });
    }
    if !lane.is_operator_stopped() {
        return Err(StorageError::LaneConflict(LaneConflictReason::StartBlocked));
    }
    tx.execute(
        "UPDATE lanes SET start_blocked_reason = NULL, updated_at_ns = max(updated_at_ns, ?2) WHERE lane_id = ?1",
        params![lane_id, at_ns],
    )?;
    bump_revision(&tx)?;
    let lane = require(&tx, lane_id)?;
    tx.commit()?;
    Ok(LaneUpdate {
        lane,
        changed: true,
    })
}

pub(crate) fn append_report(
    conn: &Connection,
    lane_id: &str,
    expected_management_revision: u64,
    input: &LaneReportInput,
    at_ns: i64,
) -> Result<LaneReportAppended, StorageError> {
    let tx = immediate(conn)?;
    let result =
        append_report_in_transaction(&tx, lane_id, expected_management_revision, input, at_ns)?;
    tx.commit()?;
    Ok(result)
}

/// Caller owns the transaction; used to commit report + semantic key + outbox.
pub(crate) fn append_report_in_transaction(
    tx: &Transaction<'_>,
    lane_id: &str,
    expected_management_revision: u64,
    input: &LaneReportInput,
    at_ns: i64,
) -> Result<LaneReportAppended, StorageError> {
    input.validate().map_err(StorageError::LaneInvalid)?;
    guard_texts("lane_report", input.guarded_texts())?;
    let artifact_refs = serde_json::to_string(&input.artifact_refs)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let question_refs = serde_json::to_string(&input.question_refs)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let lane = require(tx, lane_id)?;
    if lane.management_revision != expected_management_revision {
        return Err(StorageError::LaneManagement(
            crate::lane_management::LaneManagementError::StaleManagementRevision,
        ));
    }
    if !lane.policy.is_managed() {
        return Err(StorageError::LaneManagement(
            crate::lane_management::LaneManagementError::InvalidPolicyTransition,
        ));
    }
    let seq = lane.latest_report_seq + 1;
    let seq_param = to_i64(seq, "report sequence")?;
    let observed_brief_revision = observed_brief_revision(tx, &lane)?;
    // The limit is on the report as stored and returned, identity and counters included.
    LaneReport {
        artifact_revision: input.artifact_revision.clone(),
        failure_episode: input.failure_episode.clone(),
        lane_id: lane_id.to_owned(),
        report_seq: seq,
        status: input.status,
        summary: input.summary.clone(),
        artifact_refs: input
            .artifact_refs
            .iter()
            .cloned()
            .map(event_bus::LaneReportArtifactRef::Typed)
            .collect(),
        needs_human: input.needs_human,
        question_refs: input.question_refs.clone(),
        reason_code: input.reason_code.clone(),
        producer: input.producer,
        management_revision: lane.management_revision,
        brief_revision: observed_brief_revision,
        created_at_ns: at_ns,
    }
    .validate_size()
    .map_err(StorageError::LaneInvalid)?;
    tx.execute(
        &format!(
            "INSERT INTO lane_reports ({REPORT_COLUMNS}) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
        ),
        params![
            lane_id,
            seq_param,
            input.status.as_str(),
            input.summary,
            artifact_refs,
            input.needs_human,
            question_refs,
            input.reason_code,
            input.producer.as_str(),
            to_i64(lane.management_revision, "management revision")?,
            to_i64(observed_brief_revision, "brief revision")?,
            at_ns,
            input
                .artifact_revision
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| StorageError::Serialization(e.to_string()))?,
            input.failure_episode,
        ],
    )?;
    tx.execute(
        "UPDATE lanes SET latest_report_seq = ?2, updated_at_ns = max(updated_at_ns, ?3), \
            last_activity_at_ns = max(last_activity_at_ns, ?3) WHERE lane_id = ?1",
        params![lane_id, seq_param, at_ns],
    )?;
    crate::repo::lane_control::report_progress(tx, lane_id, lane.latest_report_seq, input, at_ns)?;
    bump_revision(tx)?;
    let report = tx.query_row(
        &format!(
            "SELECT {REPORT_COLUMNS} FROM lane_reports WHERE lane_id = ?1 AND report_seq = ?2"
        ),
        params![lane_id, seq_param],
        report_from_row,
    )?;
    let lane = require(tx, lane_id)?;
    Ok(LaneReportAppended { lane, report })
}

/// The brief revision the lane's conversation holds when it reports.
///
/// A report answers what the lane has read, not what the lead has since stored. With
/// every revision received that is the current revision. Otherwise the oldest revision
/// without a receipt (still queued, or withdrawn) holds the report at the revision before
/// it, unless a later revision was received: a revision replaces the whole brief, so the
/// newest received one is what the conversation holds. The delivery receipt (committed
/// with the conversation snapshot) decides, never the ACK, which can be lost after the
/// lane already holds the text. Receipts are written only between provider requests, so a
/// response already in flight when a revision is delivered still reports the revision it
/// was produced under. A report bound to a revision older than the current one is not the
/// current brief's Ready, so it can never be closed as if it answered the revision.
fn observed_brief_revision(tx: &Transaction<'_>, lane: &LaneRecord) -> Result<u64, StorageError> {
    let observed: Option<i64> = tx
        .query_row(
            "SELECT COALESCE(\
               (SELECT r.brief_revision_after FROM lane_instructions r \
                JOIN lane_notifications rn ON rn.notification_id = r.notification_id \
                WHERE r.lane_id = i.lane_id AND r.kind = 'brief_revision' \
                  AND r.instruction_seq > i.instruction_seq AND rn.receipt_prompt_id IS NOT NULL \
                ORDER BY r.instruction_seq DESC LIMIT 1), \
               i.brief_revision_before) \
             FROM lane_instructions i \
             JOIN lane_notifications n ON n.notification_id = i.notification_id \
             WHERE i.lane_id = ?1 AND i.kind = 'brief_revision' AND n.receipt_prompt_id IS NULL \
             ORDER BY i.instruction_seq LIMIT 1",
            [&lane.lane_id],
            |row| row.get(0),
        )
        .optional()?;
    observed.map_or(Ok(lane.brief_revision), |revision| {
        u64::try_from(revision).map_err(|_| StorageError::OutOfRange("brief revision"))
    })
}

pub(crate) fn revise_brief(
    conn: &Connection,
    lane_id: &str,
    expected_revision: u64,
    brief: &LaneBrief,
    at_ns: i64,
) -> Result<LaneUpdate, StorageError> {
    let tx = immediate(conn)?;
    let update = revise_brief_in(&tx, lane_id, expected_revision, brief, at_ns)?;
    tx.commit()?;
    Ok(update)
}

/// The brief replacement inside the caller's transaction, which owns the commit. An
/// instruction acceptance needs the brief and its delivery reservation in one commit.
pub(crate) fn revise_brief_in(
    tx: &Transaction<'_>,
    lane_id: &str,
    expected_revision: u64,
    brief: &LaneBrief,
    at_ns: i64,
) -> Result<LaneUpdate, StorageError> {
    brief.validate().map_err(StorageError::LaneInvalid)?;
    guard_texts("lane_brief", brief.guarded_texts())?;
    let lane = require(tx, lane_id)?;
    if lane.brief_revision != expected_revision {
        return Err(StorageError::StaleRevision {
            kind: "brief",
            expected: expected_revision,
            current: lane.brief_revision,
        });
    }
    if brief.report_policy != lane.policy {
        return Err(invalid(
            "report_policy",
            LaneValidationKind::Invalid("must equal the lane's current policy"),
        ));
    }
    if *brief == lane.brief {
        return Ok(LaneUpdate {
            lane,
            changed: false,
        });
    }
    let brief_json = serde_json::to_string(brief)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    tx.execute(
        "UPDATE lanes SET brief_json = ?2, brief_revision = brief_revision + 1, \
            updated_at_ns = max(updated_at_ns, ?3) WHERE lane_id = ?1",
        params![lane_id, brief_json, at_ns],
    )?;
    bump_revision(tx)?;
    let lane = require(tx, lane_id)?;
    Ok(LaneUpdate {
        lane,
        changed: true,
    })
}

/// Records real activity at `at_ns` (the stored time only moves forward).
pub(crate) fn touch_activity(
    conn: &Connection,
    lane_id: &str,
    at_ns: i64,
) -> Result<LaneRecord, StorageError> {
    let tx = immediate(conn)?;
    let lane = require(&tx, lane_id)?;
    if at_ns <= lane.last_activity_at_ns {
        return Ok(lane);
    }
    tx.execute(
        "UPDATE lanes SET last_activity_at_ns = ?2, updated_at_ns = max(updated_at_ns, ?2) \
         WHERE lane_id = ?1",
        params![lane_id, at_ns],
    )?;
    bump_revision(&tx)?;
    let lane = require(&tx, lane_id)?;
    tx.commit()?;
    Ok(lane)
}

/// Registers the semantic key of a notification for the management revision the caller
/// read; `true` when the key is new. A repeat changes nothing.
pub(crate) fn register_delivery_key(
    conn: &Connection,
    lane_id: &str,
    management_revision: u64,
    event_kind: &str,
    dedupe_key: &str,
    at_ns: i64,
) -> Result<bool, StorageError> {
    check_id("event_kind", event_kind)?;
    check_id("dedupe_key", dedupe_key)?;
    let tx = immediate(conn)?;
    let lane = require(&tx, lane_id)?;
    if lane.management_revision != management_revision {
        return Err(StorageError::StaleRevision {
            kind: "management",
            expected: management_revision,
            current: lane.management_revision,
        });
    }
    let revision = ledger_revision(&tx)?;
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO lane_delivery_keys \
            (lane_id, management_revision, event_kind, dedupe_key, ledger_revision, created_at_ns) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            lane_id,
            to_i64(management_revision, "management revision")?,
            event_kind,
            dedupe_key,
            to_i64(revision, "lane ledger revision")?,
            at_ns,
        ],
    )?;
    tx.commit()?;
    Ok(inserted > 0)
}

/// The start of the objective whose serialized form is at most
/// [`LANE_OBJECTIVE_PREVIEW_MAX_BYTES`] bytes (escapes counted), cut at a character
/// boundary.
fn preview(objective: &str) -> String {
    let mut used = 0;
    let mut preview = String::new();
    for character in objective.chars() {
        let mut buffer = [0_u8; 4];
        let escaped = serde_json::to_string(character.encode_utf8(&mut buffer))
            .map_or(usize::MAX, |json| json.len() - 2);
        if used + escaped > LANE_OBJECTIVE_PREVIEW_MAX_BYTES {
            break;
        }
        used += escaped;
        preview.push(character);
    }
    preview
}

/// One row of a listing: its position, the lane, its `request_revision` and whether a
/// close currently stands (`current_close_id IS NOT NULL`, read together with the row).
type ListRow = (i64, ListEntry);

/// A lane of a listing: a local one, or one running on a cluster core. Values live only while a
/// page of at most 21 is built.
#[allow(clippy::large_enum_variant)]
enum ListEntry {
    Local(LaneRecord, u64, bool),
    Remote(Box<crate::federation_link::FedLane>),
    /// A lane whose row does not decode but whose sort key does: it keeps its place in the
    /// order (so positions stay equal to the snapshot's) and is reported, not listed.
    Unreadable(String),
}

/// Column of the lane id and of the sort key in [`COLUMNS`].
const LANE_ID_COL: usize = 0;
const ACTIVITY_COL: usize = 17;

/// A listing row: the lane, then its `request_revision` and close mark (the two columns a
/// listing adds to [`COLUMNS`]).
fn decode_list_row(row: &Row<'_>) -> rusqlite::Result<(LaneRecord, u64, bool)> {
    let extra = COLUMNS.split(", ").count();
    Ok((from_row(row)?, row.get(extra)?, row.get(extra + 1)?))
}

/// The sort key of a row that failed to decode, as far as it still reads: its activity and
/// its id. A row with both is *placeable*; one that lacks either is not.
fn list_key(row: &Row<'_>, id_col: usize, at_col: usize) -> (Option<i64>, Option<String>) {
    (
        row.get::<_, i64>(at_col).ok(),
        row.get::<_, String>(id_col).ok(),
    )
}

fn item(
    conn: &Connection,
    lane: LaneRecord,
    request_revision: u64,
    closed: bool,
) -> Result<LaneListItem, StorageError> {
    let read = current_report_isolated(conn, &lane)?;
    let latest_report_unreadable = read.is_err();
    let latest_report = read.ok().flatten();
    Ok(LaneListItem {
        objective_preview: preview(&lane.brief.objective),
        workspace: lane.brief.workspace,
        lane_id: lane.lane_id,
        thread_id: lane.thread_id,
        policy: lane.policy,
        management_revision: lane.management_revision,
        brief_revision: lane.brief_revision,
        request_revision,
        closed,
        root_run_id: lane.root_run_id,
        generation: lane.generation,
        created_at_ns: lane.created_at_ns,
        last_activity_at_ns: lane.last_activity_at_ns,
        latest_report,
        latest_report_unreadable,
        execution: None,
    })
}

/// The latest report of a cluster lane as its state carried it, completed with the fields the
/// state leaves out.
fn remote_report(
    lane: &crate::federation_link::FedLane,
    report: &serde_json::Value,
) -> Result<LaneReport, serde_json::Error> {
    let mut report = report.clone();
    let Some(fields) = report.as_object_mut() else {
        return Err(serde::de::Error::custom("a report that is not an object"));
    };
    fields.insert("lane_id".into(), serde_json::json!(lane.lane_id));
    fields.insert("question_refs".into(), serde_json::json!([]));
    fields.insert("producer".into(), serde_json::json!("lane_agent"));
    fields.insert("created_at_ns".into(), serde_json::json!(lane.activity_ns));
    serde_json::from_value(report)
}

/// A lane running on a cluster core as a listing entry: the cluster's own values from its last
/// status read, and what the link is doing for it.
fn remote_item(
    conn: &Connection,
    lane: &crate::federation_link::FedLane,
) -> Result<LaneListItem, StorageError> {
    let current = lane.current.clone().unwrap_or(serde_json::Value::Null);
    let number = |key: &str| {
        current
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    // A report the cluster sent that this build cannot decode (a form it does not know, or a
    // value of another type) is unreadable, never "no report": only an absent or null one is that.
    let (latest_report, report_undecodable) = match current.get("latest_report") {
        None | Some(serde_json::Value::Null) => (None, false),
        Some(report) => match remote_report(lane, report) {
            Ok(report) => (Some(report), false),
            Err(error) => {
                tracing::warn!(
                    lane_id = %lane.lane_id,
                    %error,
                    "cluster lane latest report cannot be decoded; listed as unreadable"
                );
                (None, true)
            }
        },
    };
    let execution = crate::repo::federation_link::execution(conn, lane)?;
    Ok(LaneListItem {
        lane_id: lane.lane_id.clone(),
        thread_id: String::new(),
        policy: LanePolicy::parse(&lane.policy).unwrap_or(LanePolicy::Attached),
        management_revision: number("management_revision"),
        brief_revision: number("brief_revision"),
        request_revision: number("request_revision"),
        closed: lane.state.is_terminal(),
        objective_preview: lane.objective_preview.clone(),
        workspace: crate::lanes::LaneWorkspaceDeclaration::default(),
        root_run_id: None,
        generation: 0,
        created_at_ns: lane.created_at_ns,
        last_activity_at_ns: lane.activity_ns,
        latest_report,
        // The mark the cluster put into the state it sent (#1899); absent or false is readable.
        latest_report_unreadable: report_undecodable
            || current
                .get("latest_report_unreadable")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        execution: Some(serde_json::to_value(execution).unwrap_or(serde_json::Value::Null)),
    })
}

/// What a cursor is bound to: the lead, the policy filter and the effective
/// `include_closed` (an omitted flag and `false` are the same listing).
fn filter_hash(request: &LaneListRequest) -> String {
    let policy = request.policy.map_or("", LanePolicy::as_str);
    let closed = if request.include_closed {
        "include_closed"
    } else {
        "open_only"
    };
    hash_hex(&["lane_list_v2", &request.lead_thread_id, policy, closed])[..16].to_owned()
}

fn encode_cursor(snapshot_id: i64, position: i64, filter: &str) -> String {
    format!("l1.{snapshot_id}.{position}.{filter}")
}

fn decode_cursor(token: &str) -> Result<(i64, i64, &str), StorageError> {
    let malformed = || StorageError::LaneCursor(LaneCursorError::Malformed);
    let mut parts = token.split('.');
    let (Some("l1"), Some(snapshot), Some(position), Some(filter), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(malformed());
    };
    let snapshot = snapshot.parse().map_err(|_| malformed())?;
    let position = position.parse().map_err(|_| malformed())?;
    if position < 0 {
        return Err(malformed());
    }
    Ok((snapshot, position, filter))
}

/// The longest cursor [`encode_cursor`] can produce, for sizing a page before its cursor
/// exists.
fn worst_cursor() -> String {
    encode_cursor(i64::MAX, i64::MAX, &"f".repeat(16))
}

/// Takes entries from `rows` while the entry count and the serialized
/// size of the whole page (items, the cursor it may carry and its fixed fields) stay
/// inside the limits. Returns the items and the position of the first entry left out.
///
/// # Errors
/// A single entry that cannot fit a page by itself is an error, never returned
/// anyway: write-side limits keep an entry far below the budget, so this means a
/// stored lane that breaks them. A page that has no item yet but carries a warning is not
/// that error: it holds the warning alone and the entry opens the next page.
///
/// A [`ListEntry::Unreadable`] does not count toward `limit`. It is added to `unreadable` (the
/// page's warning, which may already hold names) as long as the page still fits; the page is
/// cut at one that does not fit.
///
/// Without `include_closed`, an entry that this page returns (not the one read ahead for
/// `limit + 1`, nor one that moves to the next page for size) and whose close stands now
/// makes the page `LaneCursor(Stale)`: the listing's membership was frozen while the lane
/// was open, and it must be neither returned as open nor skipped silently.
fn fill_page(
    conn: &Connection,
    rows: Vec<ListRow>,
    limit: usize,
    snapshot_revision: u64,
    include_closed: bool,
    unreadable: &mut UnreadableLanes,
) -> Result<(Vec<LaneListItem>, Option<i64>), StorageError> {
    // Sized as the page the caller may return: with the cursor and warning it may carry.
    let mut page = LaneListPage {
        items: Vec::new(),
        next_cursor: Some(worst_cursor()),
        has_more: true,
        snapshot_revision,
        unreadable_lanes: std::mem::take(unreadable),
    };
    let size = |page: &LaneListPage| {
        serde_json::to_vec(page)
            .map(|bytes| bytes.len())
            .map_err(|_| StorageError::OutOfRange("lane list page serialization"))
    };
    let mut next = None;
    for (position, listed) in rows {
        let (entry, closed) = match listed {
            ListEntry::Unreadable(lane_id) => {
                let before = page.unreadable_lanes.clone();
                page.unreadable_lanes.note(Some(&lane_id));
                // A warning alone is at most a few KiB, so an empty page always has room.
                if size(&page)? > LANE_LIST_PAGE_MAX_BYTES && !page.items.is_empty() {
                    page.unreadable_lanes = before;
                    next = Some(position);
                    break;
                }
                continue;
            }
            _ if page.items.len() >= limit => {
                next = Some(position);
                break;
            }
            ListEntry::Local(lane, request_revision, closed) => {
                (item(conn, lane, request_revision, closed)?, closed)
            }
            ListEntry::Remote(lane) => (remote_item(conn, &lane)?, lane.state.is_terminal()),
        };
        page.items.push(entry);
        let bytes = size(&page)?;
        if bytes > LANE_LIST_PAGE_MAX_BYTES {
            page.items.pop();
            if page.items.is_empty() && page.unreadable_lanes.is_empty() {
                return Err(invalid(
                    "lane_list_item",
                    LaneValidationKind::TooLarge {
                        max: LANE_LIST_PAGE_MAX_BYTES,
                        actual: bytes,
                    },
                ));
            }
            next = Some(position);
            break;
        }
        if closed && !include_closed {
            return Err(StorageError::LaneCursor(LaneCursorError::Stale));
        }
    }
    *unreadable = page.unreadable_lanes;
    Ok((page.items, next))
}

pub(crate) fn list(
    conn: &Connection,
    request: &LaneListRequest,
) -> Result<LaneListPage, StorageError> {
    check_id("lead_thread_id", &request.lead_thread_id)?;
    let limit = request.limit.clamp(1, LANE_LIST_PAGE_MAX);
    let fetch = i64::try_from(limit + 1).unwrap_or(i64::MAX);
    let filter = filter_hash(request);
    let policy = request.policy.map(LanePolicy::as_str);
    let tx = immediate(conn)?;
    let page = match &request.cursor {
        Some(token) => {
            let (snapshot_id, position, cursor_filter) = decode_cursor(token)?;
            if cursor_filter != filter {
                return Err(StorageError::LaneCursor(LaneCursorError::FilterMismatch));
            }
            let as_of: Option<i64> = tx
                .query_row(
                    "SELECT as_of_revision FROM lane_list_snapshots \
                     WHERE snapshot_id = ?1 AND filter_hash = ?2 AND lead_thread_id = ?3",
                    params![snapshot_id, filter, request.lead_thread_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(as_of) = as_of else {
                return Err(StorageError::LaneCursor(LaneCursorError::Stale));
            };
            // Membership/order are frozen. Management edits invalidate the snapshot
            // transactionally, so a later page cannot bypass the original policy filter.
            let mut statement = tx.prepare(
                "SELECT position, lane_id FROM lane_list_snapshot_rows \
                 WHERE snapshot_id = ?1 AND position >= ?2 ORDER BY position LIMIT ?3",
            )?;
            let mut rows: Vec<ListRow> = Vec::new();
            // Entries that decode; a lane that does not is read as a placeholder and does not
            // count toward the page and its read-ahead.
            let mut decodable = 0usize;
            let mut from = position;
            // A lane that is gone or no longer this lead's is skipped, as before; the scan
            // goes on until a full page (and the one read ahead) is found or the list ends.
            loop {
                let batch = statement
                    .query_map(params![snapshot_id, from, fetch], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let Some((last, _)) = batch.last() else {
                    break;
                };
                from = *last + 1;
                for (at, lane_id) in batch {
                    if lane_id.starts_with(crate::federation_link::FEDERATED_LANE_PREFIX) {
                        if let Some(lane) = crate::repo::federation_link::lane_by_id(&tx, &lane_id)?
                            .filter(|l| l.lead_thread_id == request.lead_thread_id)
                        {
                            rows.push((at, ListEntry::Remote(Box::new(lane))));
                            decodable += 1;
                        }
                        continue;
                    }
                    // Only a failing step is an error here; a failing decode comes back as a value.
                    let local = tx
                        .query_row(
                            &format!(
                                "SELECT {COLUMNS}, request_revision, current_close_id IS NOT NULL FROM lanes \
                                 WHERE lane_id = ?1 AND lead_thread_id = ?2 AND {LIVE}"
                            ),
                            params![lane_id, request.lead_thread_id],
                            |row| Ok(decode_list_row(row)),
                        )
                        .optional()?;
                    match local {
                        None => {}
                        Some(Ok((lane, revision, closed))) => {
                            rows.push((at, ListEntry::Local(lane, revision, closed)));
                            decodable += 1;
                        }
                        Some(Err(error)) => {
                            let error = StorageError::from(error);
                            if !error.is_data_decode_error() {
                                return Err(error);
                            }
                            rows.push((at, ListEntry::Unreadable(lane_id)));
                        }
                    }
                }
                if decodable >= usize::try_from(fetch).unwrap_or(usize::MAX) {
                    break;
                }
            }
            drop(statement);
            let as_of = u64::try_from(as_of)
                .map_err(|_| StorageError::OutOfRange("lane ledger revision"))?;
            let mut unreadable = UnreadableLanes::default();
            let (items, next) = fill_page(
                &tx,
                rows,
                limit,
                as_of,
                request.include_closed,
                &mut unreadable,
            )?;
            LaneListPage {
                items,
                next_cursor: next.map(|next| encode_cursor(snapshot_id, next, &filter)),
                has_more: next.is_some(),
                snapshot_revision: as_of,
                unreadable_lanes: unreadable,
            }
        }
        None => first_page(&tx, request, limit, fetch, &filter, policy)?,
    };
    tx.commit()?;
    Ok(page)
}

/// What the first page reads of a lead's own lanes.
struct LocalRead {
    /// The entries read, each with its sort key: a decoded lane, or a placeholder for a row
    /// that does not decode but has a sort key.
    rows: Vec<(i64, String, ListEntry)>,
    /// Rows with no usable sort key: the id when it still reads.
    unplaceable: Vec<Option<String>>,
    /// The statement ended before its `LIMIT`, so the read saw every row that matches.
    exhausted: bool,
}

/// Reads rows in listing order until `fetch` of them decode (or the rows end). A row that
/// does not decode uses up a slot of `LIMIT`, so the statement runs again with a doubled
/// `LIMIT` until enough rows decoded or it ended short. Any failure that is not a data
/// decode error is returned.
fn read_local(
    tx: &Transaction<'_>,
    request: &LaneListRequest,
    policy: Option<&str>,
    fetch: i64,
) -> Result<LocalRead, StorageError> {
    let wanted = usize::try_from(fetch).unwrap_or(usize::MAX);
    let mut statement = tx.prepare(&format!(
        "SELECT {COLUMNS}, request_revision, current_close_id IS NOT NULL FROM lanes \
         WHERE lead_thread_id = ?1 AND (?2 IS NULL OR policy = ?2) AND {LIVE} AND {OPEN_OR_ALL} \
         ORDER BY last_activity_at_ns DESC, lane_id LIMIT ?3"
    ))?;
    let mut bound = fetch;
    loop {
        let mut rows = statement.query(params![
            request.lead_thread_id,
            policy,
            bound,
            request.include_closed
        ])?;
        let mut read = LocalRead {
            rows: Vec::new(),
            unplaceable: Vec::new(),
            exhausted: false,
        };
        let (mut seen, mut decoded, mut ended) = (0_i64, 0_usize, false);
        while decoded < wanted {
            let Some(row) = rows.next()? else {
                ended = true;
                break;
            };
            seen += 1;
            match decode_list_row(row) {
                Ok((lane, revision, closed)) => {
                    decoded += 1;
                    read.rows.push((
                        lane.last_activity_at_ns,
                        lane.lane_id.clone(),
                        ListEntry::Local(lane, revision, closed),
                    ));
                }
                Err(error) => {
                    let error = StorageError::from(error);
                    if !error.is_data_decode_error() {
                        return Err(error);
                    }
                    match list_key(row, LANE_ID_COL, ACTIVITY_COL) {
                        (Some(at), Some(id)) => {
                            read.rows.push((at, id.clone(), ListEntry::Unreadable(id)));
                        }
                        (_, id) => read.unplaceable.push(id),
                    }
                }
            }
        }
        drop(rows);
        if ended && seen == bound {
            // The `LIMIT` may have cut the statement: read further.
            bound = bound.saturating_mul(2);
            continue;
        }
        read.exhausted = ended;
        return Ok(read);
    }
}

/// The sort key of every lane of the listing, as the snapshot orders them, and the rows
/// that have no sort key (their id when it reads).
type ScannedKeys = (Vec<(i64, String)>, Vec<Option<String>>);

fn scan_keys(
    tx: &Transaction<'_>,
    request: &LaneListRequest,
    policy: Option<&str>,
) -> Result<ScannedKeys, StorageError> {
    let mut statement = tx.prepare(&format!(
        "SELECT lane_id, last_activity_at_ns FROM lanes WHERE lead_thread_id = ?1 AND (?2 IS NULL OR policy = ?2) AND {LIVE} AND (?3 OR current_close_id IS NULL)"
    ))?;
    let mut rows = statement.query(params![
        request.lead_thread_id,
        policy,
        request.include_closed
    ])?;
    let (mut keys, mut unplaceable) = (Vec::new(), Vec::new());
    while let Some(row) = rows.next()? {
        match list_key(row, 0, 1) {
            (Some(at), Some(id)) => keys.push((at, id)),
            (_, id) => unplaceable.push(id),
        }
    }
    Ok((keys, unplaceable))
}

/// A warning that already names the rows that have no place in the order, in a fixed order
/// (a row whose id does not read last), so every first page of a listing names the same ones.
fn seeded(mut unplaceable: Vec<Option<String>>) -> UnreadableLanes {
    unplaceable.sort_by(|a, b| match (a, b) {
        (Some(a), Some(b)) => a.cmp(b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    let mut warning = UnreadableLanes::default();
    for id in &unplaceable {
        warning.note(id.as_deref());
    }
    warning
}

fn first_page(
    tx: &Transaction<'_>,
    request: &LaneListRequest,
    limit: usize,
    fetch: i64,
    filter: &str,
    policy: Option<&str>,
) -> Result<LaneListPage, StorageError> {
    let as_of = ledger_revision(tx)?;
    let read = read_local(tx, request, policy, fetch)?;
    // One listing of both kinds: the order is the same for a lane on a cluster core.
    let remotes = crate::repo::federation_link::lanes_for_listing(
        tx,
        &request.lead_thread_id,
        policy,
        request.include_closed,
    )?;
    let mut merged: Vec<(i64, String, ListEntry)> = read
        .rows
        .into_iter()
        .chain(remotes.into_iter().map(|lane| {
            (
                lane.activity_ns,
                lane.lane_id.clone(),
                ListEntry::Remote(Box::new(lane)),
            )
        }))
        .collect();
    merged.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    // Cut after the entry read ahead: the `fetch`-th one that can be listed.
    let wanted = usize::try_from(fetch).unwrap_or(usize::MAX);
    let mut listable = 0_usize;
    let cut = merged
        .iter()
        .position(|(_, _, entry)| {
            listable += usize::from(!matches!(entry, ListEntry::Unreadable(_)));
            listable == wanted
        })
        .map_or(merged.len(), |at| at + 1);
    merged.truncate(cut);
    let positioned = merged
        .into_iter()
        .enumerate()
        .map(|(index, (_, _, entry))| (i64::try_from(index).unwrap_or(i64::MAX), entry))
        .collect();
    // Rows with no sort key come from one source: this read when it saw every row, else the
    // full scan (which the snapshot needs anyway), run before the page so its size counts them.
    let (mut unreadable, scanned) = if read.exhausted {
        (seeded(read.unplaceable), None)
    } else {
        let (keys, unplaceable) = scan_keys(tx, request, policy)?;
        (seeded(unplaceable), Some(keys))
    };
    let (items, next) = fill_page(
        tx,
        positioned,
        limit,
        as_of,
        request.include_closed,
        &mut unreadable,
    )?;
    let Some(next) = next else {
        return Ok(LaneListPage {
            items,
            next_cursor: None,
            has_more: false,
            snapshot_revision: as_of,
            unreadable_lanes: unreadable,
        });
    };
    // More than one page: freeze the order so the later pages continue this listing.
    tx.execute(
        "INSERT INTO lane_list_snapshots (filter_hash, lead_thread_id, as_of_revision) \
         VALUES (?1, ?2, ?3)",
        params![
            filter,
            request.lead_thread_id,
            to_i64(as_of, "lane ledger revision")?
        ],
    )?;
    let snapshot_id = tx.last_insert_rowid();
    let mut order = match scanned {
        Some(keys) => keys,
        None => scan_keys(tx, request, policy)?.0,
    };
    order.extend(
        crate::repo::federation_link::lanes_for_listing(
            tx,
            &request.lead_thread_id,
            policy,
            request.include_closed,
        )?
        .into_iter()
        .map(|lane| (lane.activity_ns, lane.lane_id)),
    );
    order.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    {
        let mut insert = tx.prepare(
            "INSERT INTO lane_list_snapshot_rows (snapshot_id, position, lane_id) VALUES (?1, ?2, ?3)",
        )?;
        for (position, (_, lane_id)) in order.iter().enumerate() {
            insert.execute(params![
                snapshot_id,
                i64::try_from(position).unwrap_or(i64::MAX),
                lane_id
            ])?;
        }
    }
    evict_snapshots(tx, &request.lead_thread_id)?;
    Ok(LaneListPage {
        items,
        next_cursor: Some(encode_cursor(snapshot_id, next, filter)),
        has_more: true,
        snapshot_revision: as_of,
        unreadable_lanes: unreadable,
    })
}

/// Keeps the newest [`LANE_LIST_SNAPSHOTS_PER_LEAD`] listings of the lead and the
/// newest [`LANE_LIST_SNAPSHOTS_MAX`] overall. Bounded by count, never by time: a
/// cursor of an evicted listing is `stale_cursor`.
fn evict_snapshots(tx: &Transaction<'_>, lead_thread_id: &str) -> Result<(), StorageError> {
    tx.execute(
        "DELETE FROM lane_list_snapshots WHERE lead_thread_id = ?1 AND snapshot_id NOT IN \
         (SELECT snapshot_id FROM lane_list_snapshots WHERE lead_thread_id = ?1 \
          ORDER BY snapshot_id DESC LIMIT ?2)",
        params![
            lead_thread_id,
            i64::try_from(LANE_LIST_SNAPSHOTS_PER_LEAD).unwrap_or(i64::MAX)
        ],
    )?;
    tx.execute(
        "DELETE FROM lane_list_snapshots WHERE snapshot_id NOT IN \
         (SELECT snapshot_id FROM lane_list_snapshots ORDER BY snapshot_id DESC LIMIT ?1)",
        [i64::try_from(LANE_LIST_SNAPSHOTS_MAX).unwrap_or(i64::MAX)],
    )?;
    Ok(())
}

/// How many reports on each side of a question group, and that name one of its questions,
/// the context read keeps.
const GROUP_CONTEXT_SIDE: i64 = 3;

/// The reports of the lane a question group came from that help answer it: the latest
/// before it was asked, the first after, and those whose `question_refs` name one of its
/// questions. `None` when the group is unknown or not a lane's. Bounded, read-only.
pub(crate) fn group_context(
    conn: &Connection,
    group_id: &str,
) -> Result<Option<crate::lanes::QuestionGroupReports>, StorageError> {
    let Some(members) = crate::repo::user_questions::group_members(conn, group_id)? else {
        return Ok(None);
    };
    let asked_at = members[0].created_at_ns;
    let ids =
        serde_json::json!(members.iter().map(|q| q.id.as_str()).collect::<Vec<_>>()).to_string();
    let lane: Option<(String, String)> = conn
        .query_row(
            "SELECT l.lane_id, l.thread_id FROM lane_question_routes r \
             JOIN lanes l ON l.lane_id = r.lane_id WHERE r.question_id = ?1",
            [&members[0].id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((lane_id, lane_thread_id)) = lane else {
        return Ok(None);
    };
    let mut rows: std::collections::BTreeMap<u64, crate::lanes::QuestionContextRow> =
        std::collections::BTreeMap::new();
    let mut unreadable = std::collections::BTreeSet::new();
    let mut collect = |sql: String, params: &[&dyn rusqlite::ToSql]| -> Result<(), StorageError> {
        let found = read_reports(
            conn,
            &sql,
            params,
            &mut unreadable,
            "lane report cannot be decoded; left out of the question context",
        )?;
        for report in found {
            let explicit = report
                .question_refs
                .iter()
                .any(|r| members.iter().any(|q| &q.id == r));
            rows.entry(report.report_seq)
                .and_modify(|row| row.explicit |= explicit)
                .or_insert(crate::lanes::QuestionContextRow {
                    after: report.created_at_ns > asked_at,
                    explicit,
                    report,
                });
        }
        Ok(())
    };
    collect(
        format!(
            "SELECT {REPORT_COLUMNS} FROM lane_reports WHERE lane_id = ?1 AND created_at_ns <= ?2 \
             ORDER BY report_seq DESC LIMIT ?3"
        ),
        &[&lane_id, &asked_at, &GROUP_CONTEXT_SIDE],
    )?;
    collect(
        format!(
            "SELECT {REPORT_COLUMNS} FROM lane_reports WHERE lane_id = ?1 AND created_at_ns > ?2 \
             ORDER BY report_seq ASC LIMIT ?3"
        ),
        &[&lane_id, &asked_at, &GROUP_CONTEXT_SIDE],
    )?;
    collect(
        format!(
            "SELECT {REPORT_COLUMNS} FROM lane_reports r WHERE lane_id = ?1 AND EXISTS (\
             SELECT 1 FROM json_each(CASE WHEN json_valid(r.question_refs_json) THEN r.question_refs_json ELSE '[]' END) a \
             JOIN json_each(?2) b ON a.value = b.value) \
             ORDER BY report_seq DESC LIMIT ?3"
        ),
        &[&lane_id, &ids, &(GROUP_CONTEXT_SIDE * 2)],
    )?;
    Ok(Some(crate::lanes::QuestionGroupReports {
        lane_thread_id,
        reports: rows.into_values().collect(),
        unreadable: unreadable.into_iter().collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lanes::{LaneScope, LaneWorkspaceDeclaration};

    fn record(n: u32, notes: usize) -> LaneRecord {
        LaneRecord {
            lane_id: format!("lane-{n}"),
            thread_id: format!("thread-{n}"),
            origin_thread_id: "lead".into(),
            origin_run_id: "run".into(),
            creation_key: format!("k{n}"),
            scope: LaneScope::Lane,
            lead_thread_id: Some("lead".into()),
            policy: LanePolicy::Attached,
            management_revision: 1,
            detached_since_management_revision: None,
            brief: LaneBrief {
                verification_requirements: Default::default(),
                objective: "o".into(),
                inputs: vec![],
                deliverables: vec![],
                acceptance_criteria: vec!["c".into()],
                constraints: vec![],
                workspace: LaneWorkspaceDeclaration {
                    branch: None,
                    worktree: None,
                    notes: Some("n".repeat(notes)),
                },
                report_policy: LanePolicy::Attached,
            },
            brief_revision: 1,
            start_seed: String::new(),
            start_blocked_reason: None,
            root_run_id: None,
            generation: 0,
            latest_report_seq: 0,
            created_at_ns: 1,
            updated_at_ns: 1,
            last_activity_at_ns: 1,
        }
    }

    #[test]
    fn a_single_entry_larger_than_a_page_is_an_error_never_returned_anyway() {
        let conn = crate::Database::open_in_memory().unwrap();
        let rows = vec![(
            0,
            ListEntry::Local(record(1, LANE_LIST_PAGE_MAX_BYTES + 1), 0, false),
        )];
        let error = fill_page(
            &conn.conn,
            rows,
            20,
            1,
            false,
            &mut UnreadableLanes::default(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            StorageError::LaneInvalid(ref e) if e.field == "lane_list_item"
        ));
    }

    #[test]
    fn entries_are_counted_with_the_cursor_and_fixed_fields_of_the_whole_page() {
        let conn = crate::Database::open_in_memory().unwrap();
        // Three entries of about 6 KiB each: two fit under 16 KiB with the page's own
        // structure and cursor, the third does not.
        let rows = (0..3)
            .map(|n| (i64::from(n), ListEntry::Local(record(n, 6_000), 0, false)))
            .collect();
        let (items, next) = fill_page(
            &conn.conn,
            rows,
            20,
            1,
            false,
            &mut UnreadableLanes::default(),
        )
        .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(next, Some(2));
        let page = LaneListPage {
            items,
            next_cursor: Some(worst_cursor()),
            has_more: true,
            snapshot_revision: 1,
            unreadable_lanes: UnreadableLanes::default(),
        };
        assert!(serde_json::to_vec(&page).unwrap().len() <= LANE_LIST_PAGE_MAX_BYTES);
    }

    /// Only an entry the page returns can invalidate it: the entry read ahead for
    /// `limit + 1`, or one the 16 KiB budget pushes to the next page, is judged when the
    /// page that returns it is read.
    #[test]
    fn a_closed_entry_stales_a_default_page_only_when_that_page_would_return_it() {
        let conn = crate::Database::open_in_memory().unwrap();
        let rows = |closed_at: u32, notes: usize, count: u32| -> Vec<ListRow> {
            (0..count)
                .map(|n| {
                    (
                        i64::from(n),
                        ListEntry::Local(record(n, notes), 0, n == closed_at),
                    )
                })
                .collect()
        };
        let stale =
            |error: StorageError| matches!(error, StorageError::LaneCursor(LaneCursorError::Stale));
        // Returned: the page is stale in the default listing, whole in the full one.
        let error = fill_page(
            &conn.conn,
            rows(1, 10, 3),
            2,
            1,
            false,
            &mut UnreadableLanes::default(),
        )
        .unwrap_err();
        assert!(stale(error));
        let (items, next) = fill_page(
            &conn.conn,
            rows(1, 10, 3),
            2,
            1,
            true,
            &mut UnreadableLanes::default(),
        )
        .unwrap();
        assert_eq!((items.len(), next), (2, Some(2)));
        assert_eq!(
            items.iter().map(|item| item.closed).collect::<Vec<_>>(),
            [false, true]
        );
        // (a) the `limit + 1` read-ahead entry: this page succeeds and points at it.
        let (items, next) = fill_page(
            &conn.conn,
            rows(2, 10, 3),
            2,
            1,
            false,
            &mut UnreadableLanes::default(),
        )
        .unwrap();
        assert_eq!((items.len(), next), (2, Some(2)));
        // (b) a closed entry that the byte budget moves to the next page: same.
        let (items, next) = fill_page(
            &conn.conn,
            rows(2, 6_000, 3),
            20,
            1,
            false,
            &mut UnreadableLanes::default(),
        )
        .unwrap();
        assert_eq!((items.len(), next), (2, Some(2)));
    }

    /// The `notes` of one entry that leaves `spare` bytes in a page without a warning.
    fn notes_leaving(spare: usize) -> usize {
        let conn = crate::Database::open_in_memory().unwrap();
        let rows = vec![(0, ListEntry::Local(record(1, 0), 0, false))];
        let (items, _) = fill_page(
            &conn.conn,
            rows,
            20,
            1,
            false,
            &mut UnreadableLanes::default(),
        )
        .unwrap();
        let page = LaneListPage {
            items,
            next_cursor: Some(worst_cursor()),
            has_more: true,
            snapshot_revision: 1,
            unreadable_lanes: UnreadableLanes::default(),
        };
        LANE_LIST_PAGE_MAX_BYTES - serde_json::to_vec(&page).unwrap().len() - spare
    }

    #[test]
    fn unreadable_entries_do_not_count_toward_the_limit_and_are_named_up_to_the_read_ahead() {
        let conn = crate::Database::open_in_memory().unwrap();
        let rows = vec![
            (0, ListEntry::Local(record(1, 1), 0, false)),
            (1, ListEntry::Unreadable("lane-a".into())),
            (2, ListEntry::Unreadable("lane-b".into())),
            (3, ListEntry::Local(record(2, 1), 0, false)),
            (4, ListEntry::Unreadable("lane-c".into())),
            (5, ListEntry::Local(record(3, 1), 0, false)),
            (6, ListEntry::Unreadable("lane-d".into())),
        ];
        let mut unreadable = UnreadableLanes::default();
        let (items, next) = fill_page(&conn.conn, rows, 2, 1, false, &mut unreadable).unwrap();
        assert_eq!(items.len(), 2);
        // The entry read ahead is the third lane that can be listed; what follows it is later.
        assert_eq!(next, Some(5));
        assert_eq!(unreadable.lane_ids, ["lane-a", "lane-b", "lane-c"]);
    }

    #[test]
    fn an_unreadable_entry_that_does_not_fit_cuts_the_page_at_it() {
        let conn = crate::Database::open_in_memory().unwrap();
        let rows = vec![
            (0, ListEntry::Local(record(1, notes_leaving(10)), 0, false)),
            (1, ListEntry::Unreadable("lane-a".into())),
            (2, ListEntry::Local(record(2, 1), 0, false)),
        ];
        let mut unreadable = UnreadableLanes::default();
        let (items, next) = fill_page(&conn.conn, rows, 20, 1, false, &mut unreadable).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(next, Some(1));
        assert!(unreadable.is_empty());
    }

    #[test]
    fn an_entry_that_fits_alone_but_not_with_the_names_opens_the_next_page() {
        let conn = crate::Database::open_in_memory().unwrap();
        let rows = || vec![(0, ListEntry::Local(record(1, notes_leaving(10)), 0, false))];
        let mut unreadable = UnreadableLanes::default();
        for n in 0..4 {
            unreadable.note(Some(&format!("{}{n}", "a".repeat(200))));
        }
        // With the names the entry is over the budget: the page holds the names alone.
        let (items, next) = fill_page(&conn.conn, rows(), 20, 1, false, &mut unreadable).unwrap();
        assert!(items.is_empty());
        assert_eq!(next, Some(0));
        assert_eq!(unreadable.lane_ids.len(), 4);
        // The next page has no names and returns it; it never was `TooLarge`.
        let mut none = UnreadableLanes::default();
        let (items, next) = fill_page(&conn.conn, rows(), 20, 1, false, &mut none).unwrap();
        assert_eq!((items.len(), next), (1, None));
    }
}
