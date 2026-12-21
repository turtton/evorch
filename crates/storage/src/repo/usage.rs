//! Usage ledger persistence: request rows, run attribution and daily rollups.
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::StorageError;
use crate::usage::{
    RunAttribution, UsageDailyRow, UsageRequestPageQuery, UsageRequestRecord, UsageRequestRow,
    UsageStatus,
};

/// Rows rolled up per maintenance tick, so retention never blocks the writer.
const ROLLUP_BATCH: i64 = 5_000;

/// Insert records in one transaction. A request ID already present is kept and its record is
/// not replaced. Returns how many rows were newly inserted, so a caller can tell a stored record
/// from one that was ignored because the ID was taken.
pub fn insert_requests(
    conn: &Connection,
    records: &[UsageRequestRecord],
) -> Result<usize, StorageError> {
    if records.is_empty() {
        return Ok(0);
    }
    let mut inserted = 0;
    let transaction = conn.unchecked_transaction()?;
    {
        let mut statement = transaction.prepare_cached(
            "INSERT OR IGNORE INTO usage_requests (request_id, at_ns, provider, profile, model, \
             run_id, parent_run_id, role, purpose, status, failure, finish_reason, input_tokens, \
             output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, ttft_ms, \
             duration_ms, cost_usd, service_tier, usage_reported, context_tokens, \
             generation_ttft_ms, generation_span_usable) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
             ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
        )?;
        for record in records {
            let generation = storable_generation(record);
            inserted += statement.execute(params![
                record.request_id,
                record.at_ns,
                record.provider,
                record.profile,
                record.model,
                record.run_id,
                record.parent_run_id,
                record.role,
                record.purpose,
                record.status.as_str(),
                record.failure,
                record.finish_reason,
                to_i64(record.input_tokens, "input tokens")?,
                to_i64(record.output_tokens, "output tokens")?,
                to_i64(record.cache_read_tokens, "cache read tokens")?,
                to_i64(record.cache_write_tokens, "cache write tokens")?,
                record
                    .reasoning_tokens
                    .map(|value| to_i64(value, "reasoning tokens"))
                    .transpose()?,
                record
                    .ttft_ms
                    .map(|value| to_i64(value, "ttft"))
                    .transpose()?,
                to_i64(record.duration_ms, "duration")?,
                record.cost_usd.filter(|cost| cost.is_finite()),
                record.service_tier,
                record.usage_reported,
                record
                    .context_tokens
                    .map(|value| to_i64(value, "context tokens"))
                    .transpose()?,
                generation
                    .map(|observation| to_i64(observation.first_ms, "generation ttft"))
                    .transpose()?,
                generation.is_some_and(|observation| observation.usable_span),
            ])?;
        }
    }
    transaction.commit()?;
    Ok(inserted)
}

/// Replace the owner of each run; the last binding wins.
pub fn attribute_runs(
    conn: &Connection,
    attributions: &[RunAttribution],
) -> Result<(), StorageError> {
    if attributions.is_empty() {
        return Ok(());
    }
    let transaction = conn.unchecked_transaction()?;
    {
        let mut statement = transaction.prepare_cached(
            "INSERT INTO usage_run_threads (run_id, thread_id, project_id) VALUES (?1, ?2, ?3) \
             ON CONFLICT(run_id) DO UPDATE SET thread_id = excluded.thread_id, \
             project_id = excluded.project_id",
        )?;
        let mut tombstoned = transaction.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id = ?1) \
             OR EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id = ?2)",
        )?;
        for attribution in attributions {
            // A deleted run or thread keeps its usage rows but is not attributed again;
            // the fence would otherwise abort the whole batch.
            if tombstoned.query_row(params![attribution.run_id, attribution.thread_id], |row| {
                row.get::<_, bool>(0)
            })? {
                continue;
            }
            statement.execute(params![
                attribution.run_id,
                attribution.thread_id,
                attribution.project_id
            ])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

/// Fold one bounded batch of rows older than `cutoff_ns` into `usage_daily`
/// (local calendar days) and delete them. Returns the number of rows moved.
pub fn roll_up_before(conn: &Connection, cutoff_ns: i64) -> Result<usize, StorageError> {
    // Both statements select the same deterministic batch inside one transaction.
    const BATCH: &str = "SELECT rowid FROM usage_requests WHERE at_ns < ?1 \
                         ORDER BY at_ns, rowid LIMIT ?2";
    let transaction = conn.unchecked_transaction()?;
    transaction.execute(
        &format!(
            "INSERT INTO usage_daily (day, provider, profile, model, project_id, role, purpose, \
             request_count, failed_count, input_tokens, output_tokens, cache_read_tokens, \
             cache_write_tokens, reasoning_tokens, cost_usd, unpriced_input_tokens, \
             unpriced_output_tokens, unpriced_cache_read_tokens, unpriced_cache_write_tokens, \
             unreported_count, ttft_sum_ms, ttft_count, duration_sum_ms) \
             SELECT date(r.at_ns / 1000000000, 'unixepoch', 'localtime'), r.provider, \
             COALESCE(r.profile, ''), r.model, COALESCE(t.project_id, ''), COALESCE(r.role, ''), \
             COALESCE(r.purpose, ''), COUNT(*), SUM(r.status = 'failed'), SUM(r.input_tokens), \
             SUM(r.output_tokens), SUM(r.cache_read_tokens), SUM(r.cache_write_tokens), \
             COALESCE(SUM(r.reasoning_tokens), 0), COALESCE(SUM(r.cost_usd), 0), \
             SUM(CASE WHEN r.cost_usd IS NULL THEN r.input_tokens ELSE 0 END), \
             SUM(CASE WHEN r.cost_usd IS NULL THEN r.output_tokens ELSE 0 END), \
             SUM(CASE WHEN r.cost_usd IS NULL THEN r.cache_read_tokens ELSE 0 END), \
             SUM(CASE WHEN r.cost_usd IS NULL THEN r.cache_write_tokens ELSE 0 END), \
             SUM(r.usage_reported = 0), COALESCE(SUM(r.ttft_ms), 0), COUNT(r.ttft_ms), SUM(r.duration_ms) \
             FROM usage_requests r LEFT JOIN usage_run_threads t ON t.run_id = r.run_id \
             WHERE r.rowid IN ({BATCH}) \
             GROUP BY 1, 2, 3, 4, 5, 6, 7 \
             ON CONFLICT(day, provider, profile, model, project_id, role, purpose) DO UPDATE SET \
             request_count = request_count + excluded.request_count, \
             failed_count = failed_count + excluded.failed_count, \
             input_tokens = input_tokens + excluded.input_tokens, \
             output_tokens = output_tokens + excluded.output_tokens, \
             cache_read_tokens = cache_read_tokens + excluded.cache_read_tokens, \
             cache_write_tokens = cache_write_tokens + excluded.cache_write_tokens, \
             reasoning_tokens = reasoning_tokens + excluded.reasoning_tokens, \
             cost_usd = cost_usd + excluded.cost_usd, \
             unpriced_input_tokens = unpriced_input_tokens + excluded.unpriced_input_tokens, \
             unpriced_output_tokens = unpriced_output_tokens + excluded.unpriced_output_tokens, \
             unpriced_cache_read_tokens = \
             unpriced_cache_read_tokens + excluded.unpriced_cache_read_tokens, \
             unpriced_cache_write_tokens = \
             unpriced_cache_write_tokens + excluded.unpriced_cache_write_tokens, \
             unreported_count = unreported_count + excluded.unreported_count, \
             ttft_sum_ms = ttft_sum_ms + excluded.ttft_sum_ms, \
             ttft_count = ttft_count + excluded.ttft_count, \
             duration_sum_ms = duration_sum_ms + excluded.duration_sum_ms"
        ),
        params![cutoff_ns, ROLLUP_BATCH],
    )?;
    let moved = transaction.execute(
        &format!("DELETE FROM usage_requests WHERE rowid IN ({BATCH})"),
        params![cutoff_ns, ROLLUP_BATCH],
    )?;
    transaction.commit()?;
    Ok(moved)
}

const REQUEST_COLUMNS: &str = "SELECT r.request_id, r.at_ns, r.provider, r.profile, r.model, \
     r.run_id, r.parent_run_id, r.role, r.purpose, r.status, r.failure, r.finish_reason, \
     r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_write_tokens, \
     r.reasoning_tokens, r.ttft_ms, r.duration_ms, r.cost_usd, r.service_tier, NULL, NULL, \
     date(r.at_ns / 1000000000, 'unixepoch', 'localtime'), \
     time(r.at_ns / 1000000000, 'unixepoch', 'localtime'), r.usage_reported, r.context_tokens, \
     r.generation_ttft_ms, r.generation_span_usable \
     FROM usage_requests r";

/// Requests in `[from_ns, to_ns)` ordered by time, joined with their owner.
pub fn list_requests(
    conn: &Connection,
    from_ns: i64,
    to_ns: i64,
) -> Result<Vec<UsageRequestRow>, StorageError> {
    query_requests(
        conn,
        &format!(
            "{REQUEST_COLUMNS} WHERE r.at_ns >= ?1 AND r.at_ns < ?2 ORDER BY r.at_ns, r.rowid"
        ),
        params![from_ns, to_ns],
    )
}

/// At most `max_rows` of the requests in `[from_ns, to_ns)`, and whether more exist.
pub fn list_requests_limited(
    conn: &Connection,
    from_ns: i64,
    to_ns: i64,
    max_rows: usize,
) -> Result<(Vec<UsageRequestRow>, bool), StorageError> {
    let fetch = i64::try_from(max_rows)
        .unwrap_or(i64::MAX - 1)
        .saturating_add(1);
    let mut rows = query_requests(
        conn,
        &format!(
            "{REQUEST_COLUMNS} WHERE r.at_ns >= ?1 AND r.at_ns < ?2 ORDER BY r.at_ns, r.rowid LIMIT ?3"
        ),
        params![from_ns, to_ns, fetch],
    )?;
    let more = rows.len() > max_rows;
    rows.truncate(max_rows);
    Ok((rows, more))
}

/// Requests on the inclusive local days `[from_day, to_day]` (`YYYY-MM-DD`).
pub fn list_requests_in_days(
    conn: &Connection,
    from_day: &str,
    to_day: &str,
) -> Result<Vec<UsageRequestRow>, StorageError> {
    // unixepoch(day, 'utc') reads the day as local midnight and converts it to UTC.
    query_requests(
        conn,
        &format!(
            "{REQUEST_COLUMNS} WHERE r.at_ns >= unixepoch(?1, 'utc') * 1000000000 \
             AND r.at_ns < unixepoch(?2, '+1 day', 'utc') * 1000000000 \
             ORDER BY r.at_ns, r.rowid"
        ),
        params![from_day, to_day],
    )
}

/// One page of the request log, newest first (see [`UsageRequestPageQuery`]), and whether
/// rows older than the page exist. It reads `limit + 1` rows and keeps `limit`.
pub fn list_requests_page(
    conn: &Connection,
    query: &UsageRequestPageQuery<'_>,
) -> Result<(Vec<UsageRequestRow>, bool), StorageError> {
    use rusqlite::types::Value;
    // Only the conditions that are set are written, so that the time range can still be
    // answered from the index on the time.
    let mut conditions = vec![
        "r.at_ns >= unixepoch(?1, 'utc') * 1000000000".to_owned(),
        "r.at_ns < unixepoch(?2, '+1 day', 'utc') * 1000000000".to_owned(),
    ];
    let mut values: Vec<Value> = vec![
        Value::Text(query.from_day.to_owned()),
        Value::Text(query.to_day.to_owned()),
    ];
    for (condition, wanted) in [
        ("r.provider = ?", query.provider),
        ("r.model = ?", query.model),
        ("r.role = ?", query.role),
        ("r.purpose = ?", query.purpose),
        ("r.run_id = ?", query.run_id),
    ] {
        if let Some(wanted) = wanted {
            bind(
                &mut conditions,
                &mut values,
                condition,
                Value::Text(wanted.to_owned()),
            );
        }
    }
    if let Some(run_ids) = query.run_ids {
        let ids = serde_json::Value::from(run_ids.to_vec()).to_string();
        bind(
            &mut conditions,
            &mut values,
            "r.run_id IN (SELECT value FROM json_each(?))",
            Value::Text(ids),
        );
    }
    if query.failed_only {
        conditions.push("r.status = 'failed'".to_owned());
    }
    if let Some((at_ns, request_id)) = query.before {
        // `<=` on its own lets the index bound the scan; the tie on the time is then broken
        // by the id.
        bind(
            &mut conditions,
            &mut values,
            "r.at_ns <= ?",
            Value::Integer(at_ns),
        );
        values.push(Value::Text(request_id.to_owned()));
        let (at, id) = (values.len() - 1, values.len());
        conditions.push(format!("(r.at_ns < ?{at} OR r.request_id < ?{id})"));
    }
    let fetch = i64::try_from(query.limit)
        .unwrap_or(i64::MAX - 1)
        .saturating_add(1);
    if let Some(project) = query.project_id {
        // The project of a request is that of the thread its run belongs to, settled run by run
        // while the rows are read newest first, so the read stops once the page is full. Only
        // the keys are read for the rows that are passed over; the page is read in full after.
        let scan = format!(
            "SELECT r.request_id, r.run_id FROM usage_requests r WHERE {} \
             ORDER BY r.at_ns DESC, r.request_id DESC",
            conditions.join(" AND ")
        );
        let wanted = query.limit.saturating_add(1);
        // One snapshot for the keys and the page read from them.
        let snapshot = conn.unchecked_transaction()?;
        let ids = of_project(
            &snapshot,
            &scan,
            rusqlite::params_from_iter(values),
            project,
            wanted,
        )?;
        let more = ids.len() > query.limit;
        let ids = serde_json::Value::from(ids).to_string();
        let mut rows = query_requests(
            &snapshot,
            &format!(
                "{REQUEST_COLUMNS} WHERE r.request_id IN (SELECT value FROM json_each(?1)) \
                 ORDER BY r.at_ns DESC, r.request_id DESC"
            ),
            params![ids],
        )?;
        snapshot.commit()?;
        rows.truncate(query.limit);
        return Ok((rows, more));
    }
    values.push(Value::Integer(fetch));
    let sql = format!(
        "{REQUEST_COLUMNS} WHERE {} ORDER BY r.at_ns DESC, r.request_id DESC LIMIT ?{}",
        conditions.join(" AND "),
        values.len()
    );
    let mut rows = query_requests(conn, &sql, rusqlite::params_from_iter(values))?;
    let more = rows.len() > query.limit;
    rows.truncate(query.limit);
    Ok((rows, more))
}

/// Adds `condition` (written with one `?`) and its value as the next numbered parameter.
fn bind(
    conditions: &mut Vec<String>,
    values: &mut Vec<rusqlite::types::Value>,
    condition: &str,
    value: rusqlite::types::Value,
) {
    values.push(value);
    conditions.push(condition.replace('?', &format!("?{}", values.len())));
}

/// Requests made by `run_ids` ordered by time, joined with their owner.
pub fn list_requests_for_runs(
    conn: &Connection,
    run_ids: &[String],
) -> Result<Vec<UsageRequestRow>, StorageError> {
    let ids = serde_json::to_string(run_ids)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    query_requests(
        conn,
        &format!(
            "{REQUEST_COLUMNS} WHERE r.run_id IN (SELECT value FROM json_each(?1)) \
             ORDER BY r.at_ns, r.rowid"
        ),
        params![ids],
    )
}

/// Today's local day and its midnight bounds, on the same clock as the ledger days.
pub fn local_clock(conn: &Connection) -> Result<crate::usage::LocalClock, StorageError> {
    Ok(conn.query_row(
        "SELECT date('now', 'localtime'), \
         unixepoch(date('now', 'localtime'), 'utc') * 1000000000, \
         unixepoch(date('now', 'localtime'), '+1 day', 'utc') * 1000000000",
        [],
        |row| {
            Ok(crate::usage::LocalClock {
                today: row.get(0)?,
                day_start_ns: row.get(1)?,
                day_end_ns: row.get(2)?,
            })
        },
    )?)
}

/// Today's local calendar day, `YYYY-MM-DD`, on the same clock as the ledger days.
pub fn local_today(conn: &Connection) -> Result<String, StorageError> {
    Ok(conn.query_row("SELECT date('now', 'localtime')", [], |row| row.get(0))?)
}

fn query_requests(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<UsageRequestRow>, StorageError> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query(params)?;
    let mut owners = Owners::new(conn);
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let run: Option<String> = row.get(5)?;
        let owner = match run.as_deref() {
            Some(run) => owners.of(run)?,
            None => Owner::default(),
        };
        let record = request_record(row)?;
        result.push(UsageRequestRow {
            record,
            day: row.get(23)?,
            time: row.get(24)?,
            thread_id: owner.thread_id,
            project_id: owner.project_id,
        });
    }
    Ok(result)
}

/// The ids of the first `wanted` requests of `scan` (`request_id, run_id` rows) whose run belongs
/// to a thread of `project`.
fn of_project(
    conn: &Connection,
    scan: &str,
    params: impl rusqlite::Params,
    project: &str,
    wanted: usize,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(scan)?;
    let mut rows = statement.query(params)?;
    let mut owners = Owners::new(conn);
    let mut ids = Vec::new();
    while ids.len() < wanted {
        let Some(row) = rows.next()? else { break };
        let Some(run) = row.get::<_, Option<String>>(1)? else {
            continue;
        };
        if owners.of(&run)?.project_id.as_deref() == Some(project) {
            ids.push(row.get(0)?);
        }
    }
    Ok(ids)
}

/// The thread and project a run belongs to; both none when no thread owns it.
#[derive(Clone, Default)]
struct Owner {
    thread_id: Option<String>,
    project_id: Option<String>,
}

/// Resolves the owner of runs from the canonical run ownership (the one the thread filter
/// and the thread usage use), not from the usage attribution table, which nothing in the
/// product writes. A run is resolved once however many requests it made.
struct Owners<'a> {
    conn: &'a Connection,
    known: std::collections::HashMap<String, Owner>,
}

impl<'a> Owners<'a> {
    fn new(conn: &'a Connection) -> Self {
        Self {
            conn,
            known: std::collections::HashMap::new(),
        }
    }

    fn of(&mut self, run_id: &str) -> Result<Owner, StorageError> {
        if let Some(owner) = self.known.get(run_id) {
            return Ok(owner.clone());
        }
        let thread_id = super::threads::resolve_thread_id(self.conn, run_id)?;
        let project_id = match &thread_id {
            Some(thread) => self
                .conn
                .prepare_cached("SELECT project_id FROM threads WHERE thread_id = ?1")?
                .query_row([thread], |row| row.get::<_, Option<String>>(0))
                .optional()?
                .flatten(),
            None => None,
        };
        let owner = Owner {
            thread_id,
            project_id,
        };
        self.known.insert(run_id.to_owned(), owner.clone());
        Ok(owner)
    }
}

/// Rolled-up days in the inclusive `[from_day, to_day]` range (`YYYY-MM-DD`).
pub fn list_daily(
    conn: &Connection,
    from_day: &str,
    to_day: &str,
) -> Result<Vec<UsageDailyRow>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT day, provider, profile, model, project_id, role, purpose, request_count, \
         failed_count, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, \
         reasoning_tokens, cost_usd, unpriced_input_tokens, unpriced_output_tokens, \
         unpriced_cache_read_tokens, unpriced_cache_write_tokens, ttft_sum_ms, ttft_count, \
         duration_sum_ms, unreported_count FROM usage_daily WHERE day >= ?1 AND day <= ?2 \
         ORDER BY day, provider, profile, model, project_id, role, purpose",
    )?;
    let mut rows = statement.query(params![from_day, to_day])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let count = |index: usize, name: &'static str| -> Result<u64, StorageError> {
            from_i64(row.get(index)?, name)
        };
        result.push(UsageDailyRow {
            day: row.get(0)?,
            provider: row.get(1)?,
            profile: non_empty(row.get(2)?),
            model: row.get(3)?,
            project_id: non_empty(row.get(4)?),
            role: non_empty(row.get(5)?),
            purpose: non_empty(row.get(6)?),
            request_count: count(7, "request count")?,
            failed_count: count(8, "failed count")?,
            input_tokens: count(9, "input tokens")?,
            output_tokens: count(10, "output tokens")?,
            cache_read_tokens: count(11, "cache read tokens")?,
            cache_write_tokens: count(12, "cache write tokens")?,
            reasoning_tokens: count(13, "reasoning tokens")?,
            cost_usd: row.get(14)?,
            unpriced_input_tokens: count(15, "unpriced input tokens")?,
            unpriced_output_tokens: count(16, "unpriced output tokens")?,
            unpriced_cache_read_tokens: count(17, "unpriced cache read tokens")?,
            unpriced_cache_write_tokens: count(18, "unpriced cache write tokens")?,
            ttft_sum_ms: count(19, "ttft sum")?,
            ttft_count: count(20, "ttft count")?,
            duration_sum_ms: count(21, "duration sum")?,
            unreported_count: count(22, "unreported count")?,
        });
    }
    Ok(result)
}

/// The observation as it may be stored: a row whose first output is later than the
/// request's own duration is not a measurement of this attempt. Only that observation is
/// dropped (with a diagnostic that carries no body); the row, its price and the rest of
/// the batch are kept.
fn storable_generation(record: &UsageRequestRecord) -> Option<event_bus::GenerationObservation> {
    let observation = record.generation?;
    if observation.first_ms > record.duration_ms {
        tracing::warn!(
            request_id = %record.request_id,
            provider = %record.provider,
            model = %record.model,
            first_ms = observation.first_ms,
            duration_ms = record.duration_ms,
            "generation observation is later than the request duration; dropped"
        );
        return None;
    }
    Some(observation)
}

fn request_record(row: &Row<'_>) -> Result<UsageRequestRecord, StorageError> {
    let optional = |index: usize, name: &'static str| -> Result<Option<u64>, StorageError> {
        row.get::<_, Option<i64>>(index)?
            .map(|value| from_i64(value, name))
            .transpose()
    };
    Ok(UsageRequestRecord {
        request_id: row.get(0)?,
        at_ns: row.get(1)?,
        provider: row.get(2)?,
        profile: row.get(3)?,
        model: row.get(4)?,
        run_id: row.get(5)?,
        parent_run_id: row.get(6)?,
        role: row.get(7)?,
        purpose: row.get(8)?,
        status: UsageStatus::parse(&row.get::<_, String>(9)?),
        failure: row.get(10)?,
        finish_reason: row.get(11)?,
        input_tokens: from_i64(row.get(12)?, "input tokens")?,
        output_tokens: from_i64(row.get(13)?, "output tokens")?,
        cache_read_tokens: from_i64(row.get(14)?, "cache read tokens")?,
        cache_write_tokens: from_i64(row.get(15)?, "cache write tokens")?,
        reasoning_tokens: optional(16, "reasoning tokens")?,
        ttft_ms: optional(17, "ttft")?,
        duration_ms: from_i64(row.get(18)?, "duration")?,
        cost_usd: row.get(19)?,
        service_tier: row.get(20)?,
        usage_reported: row.get(25)?,
        context_tokens: optional(26, "context tokens")?,
        generation: stored_generation(row)?,
    })
}

/// Read the generation observation of a row. A value the schema cannot hold (a negative
/// or non-integer column, a type the reader rejects) only invalidates that observation:
/// the rest of the row and the rest of the list stay readable, with a diagnostic that
/// carries no body.
fn stored_generation(
    row: &Row<'_>,
) -> Result<Option<event_bus::GenerationObservation>, StorageError> {
    let first = match row.get::<_, Option<i64>>(27) {
        Ok(Some(value)) => value,
        Ok(None) => return Ok(None),
        Err(error) => {
            tracing::warn!(%error, "stored generation ttft is unreadable; ignored");
            return Ok(None);
        }
    };
    let first_ms = match u64::try_from(first) {
        Ok(value) => value,
        Err(_) => {
            tracing::warn!(
                first_ms = first,
                "stored generation ttft is negative; ignored"
            );
            return Ok(None);
        }
    };
    let usable_span = match row.get::<_, bool>(28) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "stored generation span flag is unreadable; ignored");
            return Ok(None);
        }
    };
    Ok(Some(event_bus::GenerationObservation {
        first_ms,
        usable_span,
    }))
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn to_i64(value: u64, name: &'static str) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::OutOfRange(name))
}

fn from_i64(value: i64, name: &'static str) -> Result<u64, StorageError> {
    u64::try_from(value).map_err(|_| StorageError::OutOfRange(name))
}

/// Resolve ownership and read evidence in the same SQLite snapshot. An empty
/// result for a valid run differs from an absent/unknown binding. The mutable
/// usage attribution table is deliberately not consulted.
pub fn scoped_failed_attempts(
    conn: &Connection,
    project_id: &str,
    project_root: &str,
    thread: &str,
    run: &str,
    exact: Option<&str>,
) -> Result<Option<Vec<crate::usage::FailedAttempt>>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT u.request_id, u.at_ns,
                CASE WHEN length(CAST(u.failure AS BLOB)) <= 32 THEN u.failure END,
                CASE WHEN length(CAST(u.role AS BLOB)) <= 32 THEN u.role END
           FROM thread_runs tr JOIN threads t ON t.thread_id = tr.thread_id
           LEFT JOIN usage_requests u ON u.run_id = tr.run_id AND u.status = 'failed'
             AND length(CAST(u.request_id AS BLOB)) BETWEEN 1 AND 128
             AND (?5 IS NULL OR u.request_id = ?5)
          WHERE tr.run_id = ?1 AND t.thread_id = ?2 AND t.project_root = ?3
            AND (t.project_id IS NULL OR t.project_id = ?4)
            AND NOT EXISTS (SELECT 1 FROM thread_tombstones WHERE thread_id = t.thread_id)
            AND NOT EXISTS (SELECT 1 FROM run_tombstones WHERE run_id = tr.run_id)
          ORDER BY u.at_ns DESC, u.request_id DESC LIMIT ?6",
    )?;
    let mut rows = stmt.query(params![
        run,
        thread,
        project_root,
        project_id,
        exact,
        if exact.is_some() { 1 } else { 20 }
    ])?;
    let mut attempts = None;
    while let Some(row) = rows.next()? {
        let attempts = attempts.get_or_insert_with(Vec::new);
        if let Some(request_id) = row.get(0)? {
            attempts.push(crate::usage::FailedAttempt {
                request_id,
                at_ns: row.get(1)?,
                failure: row.get(2)?,
                role: row.get(3)?,
            });
        }
    }
    Ok(attempts)
}

#[cfg(test)]
mod setup_evidence_tests {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    #[test]
    fn setup_reader_uses_only_authoritative_binding_and_failed_attempt_columns() {
        let db = crate::Database::open_in_memory().unwrap();
        db.conn.execute_batch("INSERT INTO threads (thread_id,project_id,project_root,created_at_ns,updated_at_ns,source) VALUES
              ('t','p','/registered',0,0,'host'), ('u','q','/alternate',0,0,'host'), ('unknown','p',NULL,0,0,'host');
            INSERT INTO thread_runs VALUES ('r','t','r',0), ('other','u','other',0), ('unbound','unknown','unbound',0);
            INSERT INTO usage_run_threads (run_id,thread_id,project_id) VALUES ('other','t','p');
            INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,status,failure,role)
                VALUES ('ok',3,'private','private','r','ok',NULL,NULL),
                       ('f',2,'private','private','r','failed','Auth','worker'),
                       ('g',1,'private','private','r','failed','Timeout','worker'),
                       ('other-f',5,'private','private','other','failed','Auth','worker');
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<22)
                INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,status,failure)
                SELECT printf('older%02d',i), 0, 'private', 'private', 'r', 'failed', 'Transport' FROM n;").unwrap();
        db.conn
            .authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Select | AuthAction::Function { .. } | AuthAction::Recursive => {
                    Authorization::Allow
                }
                AuthAction::Read {
                    table_name,
                    column_name,
                } => match (table_name, column_name) {
                    (
                        "usage_requests",
                        "request_id" | "at_ns" | "failure" | "role" | "run_id" | "status",
                    )
                    | ("threads", "thread_id" | "project_id" | "project_root")
                    | ("thread_runs", "run_id" | "thread_id")
                    | ("thread_tombstones", "thread_id")
                    | ("run_tombstones", "run_id") => Authorization::Allow,
                    _ => Authorization::Deny,
                },
                _ => Authorization::Deny,
            }))
            .unwrap();
        let read = |root, thread, run, exact| {
            db.scoped_failed_attempts("p", root, thread, run, exact)
                .unwrap()
        };
        let rows = read("/registered", "t", "r", None).unwrap();
        assert_eq!(rows.len(), 20);
        assert_eq!(rows[0].request_id, "f");
        assert_eq!(rows[1].request_id, "g");
        assert_eq!(
            read("/registered", "t", "r", Some("g")).unwrap()[0].at_ns,
            1
        );
        assert!(
            read("/registered", "t", "r", Some("ok"))
                .unwrap()
                .is_empty()
        );
        assert!(
            read("/registered", "t", "r", Some("other-f"))
                .unwrap()
                .is_empty()
        );
        assert!(read("/registered", "t", "other", None).is_none());
        assert!(read("/alternate", "t", "r", None).is_none());
        assert!(read("/registered", "unknown", "unbound", None).is_none());
        db.conn
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
        assert!(super::roll_up_before(&db.conn, 2).unwrap() > 0);
        assert!(read("/registered", "t", "r", Some("g")).unwrap().is_empty());
        db.conn
            .execute("INSERT INTO thread_tombstones VALUES ('t','t',0)", [])
            .unwrap();
        assert!(read("/registered", "t", "r", None).is_none());
    }
}
