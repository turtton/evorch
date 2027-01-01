//! Thread rows, run bindings and the thread-scoped reads built on them.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::lenient::{Lenient, Skipped};
use crate::threads::{
    MAX_RUN_LINKS, MAX_THREAD_PAGE, RunTerminalSummary, ThreadCursor, ThreadLineageKind,
    ThreadPage, ThreadRow, ThreadRunRow, ThreadSource, ThreadUpsert, ThreadWriter,
    parse_chat_run_name,
};
use crate::{RunContextRecord, RunLedgerEntry, StorageError};

const COLUMNS: &str = "thread_id, project_id, project_root, title, root_run_id, chat_role, \
                       parent_thread_id, lineage_kind, fork_point_run_id, \
                       fork_point_context_len, escalation_source_run_id, archived, superseded, \
                       created_at_ns, updated_at_ns, source, archived_at_ns, pinned, archive_revision, \
                       pin_revision";

/// Whether the thread is invisible because a confirmed deletion tombstoned it.
const THREAD_LIVE: &str = "thread_id NOT IN (SELECT thread_id FROM thread_tombstones)";

/// How the host's archive and pin series merge into a stored row. `{r}` is the
/// stored revision column, `{p}` the supplied value and `{rev}` the supplied
/// revision. Parameters are numbered so that a series is applied only when the
/// host supplied its flag.
///
/// - Revision not initialised (NULL): adopt the supplied series as it is. The
///   time is never invented: it stays NULL unless supplied.
/// - Newer revision: replace. Older: ignore. Equal: keep the protective side
///   (archived / pinned wins) so concurrent edits never lose protection.
fn series_sql(flag: &str, time: Option<&str>, revision: &str, p: &str, rev: &str) -> Vec<String> {
    let adopt =
        format!("({p} IS NOT NULL AND (threads.{revision} IS NULL OR {rev} > threads.{revision}))");
    let tie = format!(
        "({p} IS NOT NULL AND threads.{revision} IS NOT NULL AND {rev} = threads.{revision})"
    );
    let mut updates = vec![
        format!(
            "{flag} = CASE WHEN {adopt} THEN {p} WHEN {tie} THEN max(threads.{flag}, {p}) \
             ELSE threads.{flag} END"
        ),
        format!("{revision} = CASE WHEN {adopt} THEN {rev} ELSE threads.{revision} END"),
    ];
    if let Some(time) = time {
        updates.push(format!(
            "{time} = CASE WHEN {adopt} THEN (CASE WHEN {p} = 1 THEN ?16 END) \
             WHEN {tie} AND threads.{flag} = 0 AND {p} = 1 THEN ?16 \
             ELSE threads.{time} END"
        ));
    }
    updates
}

/// Nullable definition columns merged one by one, in parameter order from `?2`.
const MERGED: [&str; 10] = [
    "project_id",
    "project_root",
    "title",
    "root_run_id",
    "chat_role",
    "parent_thread_id",
    "lineage_kind",
    "fork_point_run_id",
    "fork_point_context_len",
    "escalation_source_run_id",
];

/// The host replaces what it supplies. The runtime only fills what a host row
/// left empty, and replaces its own or backfilled values. `NULL` never erases.
fn upsert_sql(writer: ThreadWriter) -> String {
    let (merge, flag, created_at, source) = match writer {
        ThreadWriter::Host => (
            "{c} = COALESCE(excluded.{c}, threads.{c})",
            "{c} = COALESCE({p}, threads.{c})",
            "CASE WHEN excluded.created_at_ns > 0 THEN excluded.created_at_ns \
             ELSE threads.created_at_ns END",
            "'host'",
        ),
        ThreadWriter::Runtime => (
            "{c} = CASE WHEN threads.source = 'host' THEN COALESCE(threads.{c}, excluded.{c}) \
             ELSE COALESCE(excluded.{c}, threads.{c}) END",
            "{c} = CASE WHEN threads.source = 'host' OR {p} IS NULL THEN threads.{c} ELSE {p} END",
            "CASE WHEN threads.created_at_ns > 0 THEN threads.created_at_ns \
             ELSE excluded.created_at_ns END",
            "CASE WHEN threads.source = 'host' THEN 'host' ELSE 'runtime' END",
        ),
    };
    let mut updates: Vec<String> = MERGED
        .iter()
        .map(|column| {
            let merged = merge.replace("{c}", column);
            if *column == "root_run_id" && writer == ThreadWriter::Runtime {
                // The runtime alone knows which run now roots a thread; the host mirror never
                // supplies it. A thread the sidebar already projected must still follow its
                // conversation to a new root, or readers of the stored root go stale.
                "root_run_id = COALESCE(excluded.root_run_id, threads.root_run_id)".to_owned()
            } else if *column == "lineage_kind" {
                // A lane thread keeps its kind: the ledger owns it, not a mirror.
                let value = merged.trim_start_matches("lineage_kind = ");
                format!("lineage_kind = CASE WHEN threads.lineage_kind = 'lane' THEN 'lane' ELSE {value} END")
            } else {
                merged
            }
        })
        .collect();
    match writer {
        ThreadWriter::Host => {
            updates.extend(series_sql(
                "archived",
                Some("archived_at_ns"),
                "archive_revision",
                "?12",
                "?18",
            ));
            updates.extend(series_sql("pinned", None, "pin_revision", "?17", "?19"));
            updates.push(flag.replace("{c}", "superseded").replace("{p}", "?13"));
        }
        // The runtime never writes the archive and pin series, `archived` included.
        ThreadWriter::Runtime => {
            updates.push(flag.replace("{c}", "superseded").replace("{p}", "?13"));
        }
    }
    updates.push(format!("created_at_ns = {created_at}"));
    updates.push("updated_at_ns = max(threads.updated_at_ns, excluded.updated_at_ns)".into());
    updates.push(format!("source = {source}"));
    let (inserted_source, archived, series) = match writer {
        ThreadWriter::Host => (
            ThreadSource::Host,
            "COALESCE(?12, 0)",
            "CASE WHEN COALESCE(?12, 0) = 1 THEN ?16 END, COALESCE(?17, 0), \
             CASE WHEN ?12 IS NOT NULL THEN ?18 END, CASE WHEN ?17 IS NOT NULL THEN ?19 END",
        ),
        ThreadWriter::Runtime => (ThreadSource::Runtime, "0", "NULL, 0, NULL, NULL"),
    };
    format!(
        "INSERT INTO threads ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, \
         {archived}, COALESCE(?13, 0), ?14, ?15, '{}', {series}) \
         ON CONFLICT(thread_id) DO UPDATE SET {}",
        inserted_source.as_str(),
        updates.join(", ")
    )
}

/// Write a batch atomically; one invalid definition rejects the whole batch.
///
/// A host definition whose thread, parent thread, root run or escalation source
/// was tombstoned is left out before the statement runs, so a deleted thread's
/// late mirror cannot abort the rest of the batch; the count of those is
/// returned. A runtime definition of such an identity (a new child thread, a
/// lineage record) is refused with `StorageError::Tombstoned` instead: the
/// caller is creating something new and must not be told it worked.
pub(crate) fn upsert(
    conn: &Connection,
    writer: ThreadWriter,
    threads: &[ThreadUpsert],
) -> Result<usize, StorageError> {
    if threads.is_empty() {
        return Ok(0);
    }
    // Reserve the writer before the tombstone/archive reads. A deferred
    // read-to-write upgrade can return BUSY without invoking busy_timeout.
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let skipped = upsert_in(&transaction, writer, threads)?;
    transaction.commit()?;
    Ok(skipped)
}

/// The caller owns the transaction, including any membership fence.
pub(crate) fn upsert_in(
    transaction: &Connection,
    writer: ThreadWriter,
    threads: &[ThreadUpsert],
) -> Result<usize, StorageError> {
    threads.iter().try_for_each(ThreadUpsert::validate)?;
    let redactor = secret_guard::SecretRedactor::from_env();
    let mut skipped = 0;
    {
        let mut statement = transaction.prepare(&upsert_sql(writer))?;
        for thread in threads {
            if let Some(error) = tombstoned_identity(transaction, thread)? {
                match writer {
                    ThreadWriter::Host => {
                        skipped += 1;
                        continue;
                    }
                    ThreadWriter::Runtime => return Err(error),
                }
            }
            let title = thread
                .title
                .as_deref()
                .map(|title| redactor.redact(title).text);
            let fork_point_context_len = thread
                .fork_point_context_len
                .map(|length| {
                    i64::try_from(length).map_err(|_| StorageError::OutOfRange("fork point length"))
                })
                .transpose()?;
            let archived_before = match writer {
                ThreadWriter::Host => archived_flag(transaction, &thread.thread_id)?,
                ThreadWriter::Runtime => false,
            };
            let base = params![
                thread.thread_id,
                thread.project_id,
                thread.project_root,
                title,
                thread.root_run_id,
                thread.chat_role,
                thread.parent_thread_id,
                thread
                    .lineage_kind
                    .filter(|kind| *kind != ThreadLineageKind::Lane)
                    .map(ThreadLineageKind::as_str),
                thread.fork_point_run_id,
                fork_point_context_len,
                thread.escalation_source_run_id,
                thread.archived,
                thread.superseded,
                thread.created_at_ns,
                thread.updated_at_ns,
            ];
            match writer {
                ThreadWriter::Runtime => statement.execute(base)?,
                ThreadWriter::Host => {
                    statement.execute(rusqlite::params_from_iter(base.iter().copied().chain([
                        &thread.archived_at_ns as &dyn rusqlite::ToSql,
                        &thread.pinned,
                        &revision_param(thread.archive_revision)?,
                        &revision_param(thread.pin_revision)?,
                    ])))?
                }
            };
            // Only the host writes the archive series, so only it can flip the flag.
            if writer == ThreadWriter::Host {
                let archived_after = archived_flag(transaction, &thread.thread_id)?;
                let index = crate::repo::thread_index::SqliteThreadIndex::new(transaction);
                if !archived_before && archived_after {
                    index.archive_runs(&thread.thread_id)?;
                } else if archived_before && !archived_after {
                    index.unarchive_runs(&thread.thread_id)?;
                }
            }
        }
    }
    Ok(skipped)
}

/// The stored `archived` flag; a thread with no row counts as not archived.
fn archived_flag(conn: &Connection, thread_id: &str) -> Result<bool, StorageError> {
    Ok(conn
        .prepare_cached("SELECT archived FROM threads WHERE thread_id = ?1")?
        .query_row([thread_id], |row| row.get(0))
        .optional()?
        .unwrap_or(false))
}

fn revision_param(revision: u64) -> Result<i64, StorageError> {
    i64::try_from(revision).map_err(|_| StorageError::OutOfRange("thread revision"))
}

/// The tombstoned identity a definition touches, if any.
fn tombstoned_identity(
    conn: &Connection,
    thread: &ThreadUpsert,
) -> Result<Option<StorageError>, StorageError> {
    let thread_ids = [Some(&thread.thread_id), thread.parent_thread_id.as_ref()];
    for thread_id in thread_ids.into_iter().flatten() {
        let hit: bool = conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id = ?1)")?
            .query_row([thread_id], |row| row.get(0))?;
        if hit {
            return Ok(Some(StorageError::Tombstoned {
                run_id: None,
                thread_id: Some(thread_id.clone()),
            }));
        }
    }
    for (provenance, run_id) in [
        (false, thread.root_run_id.as_ref()),
        (true, thread.escalation_source_run_id.as_ref()),
    ] {
        let Some(run_id) = run_id else { continue };
        let hit: bool = conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id = ?1)")?
            .query_row([run_id], |row| row.get(0))?;
        // A mirror may explicitly repeat an existing lane's historical source.
        // Root/owner/parent fences above remain strict; a new source is never adopted.
        if hit && provenance && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM threads t JOIN lanes l ON l.thread_id=t.thread_id WHERE t.thread_id=?1 AND t.escalation_source_run_id=?2)",
            params![thread.thread_id, run_id], |row| row.get::<_, bool>(0),
        )? {
            continue;
        }
        if hit {
            return Ok(Some(StorageError::Tombstoned {
                run_id: Some(run_id.clone()),
                thread_id: None,
            }));
        }
    }
    Ok(None)
}

pub(crate) fn get(conn: &Connection, thread_id: &str) -> Result<Option<ThreadRow>, StorageError> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM threads WHERE thread_id = ?1 AND {THREAD_LIVE}"
        ))?
        .query_row([thread_id], thread_from_row)
        .optional()?)
}

pub(crate) fn in_project(
    conn: &Connection,
    project_root: &str,
    cursor: Option<&ThreadCursor>,
    limit: usize,
    include_archived: bool,
) -> Result<ThreadPage, StorageError> {
    let live = if include_archived {
        THREAD_LIVE.to_owned()
    } else {
        format!("archived = 0 AND {THREAD_LIVE}")
    };
    let limit = limit.clamp(1, MAX_THREAD_PAGE);
    let fetch = i64::try_from(limit + 1).map_err(|_| StorageError::OutOfRange("thread page"))?;
    let mut threads = match cursor {
        None => {
            let mut statement = conn.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM threads WHERE project_root = ?1 AND {live} \
                 ORDER BY updated_at_ns DESC, thread_id DESC LIMIT ?2"
            ))?;
            statement
                .query_map(params![project_root, fetch], thread_from_row)?
                .collect::<Result<Vec<_>, _>>()?
        }
        Some(cursor) => {
            let mut statement = conn.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM threads WHERE project_root = ?1 AND {live} \
                 AND (updated_at_ns < ?2 OR (updated_at_ns = ?2 AND thread_id < ?3)) \
                 ORDER BY updated_at_ns DESC, thread_id DESC LIMIT ?4"
            ))?;
            statement
                .query_map(
                    params![project_root, cursor.updated_at_ns, cursor.thread_id, fetch],
                    thread_from_row,
                )?
                .collect::<Result<Vec<_>, _>>()?
        }
    };
    let next_cursor = if threads.len() > limit {
        threads.truncate(limit);
        threads.last().map(|last| ThreadCursor {
            updated_at_ns: last.updated_at_ns,
            thread_id: last.thread_id.clone(),
        })
    } else {
        None
    };
    Ok(ThreadPage {
        threads,
        next_cursor,
    })
}

/// [`in_project`] over every thread, archived included, that leaves out the rows that do not
/// decode. The statement has no `LIMIT`: rows are read in order and the read stops after
/// `limit` that decoded, so a run of damaged rows never shortens a page. Stepping stops at
/// the first row beyond the page without decoding it, so a row is counted by the page that
/// would have listed it and never twice. The next page starts after the last thread that
/// decoded, a value read from a healthy row.
pub(crate) fn in_project_lenient(
    conn: &Connection,
    project_root: &str,
    cursor: Option<&ThreadCursor>,
    limit: usize,
) -> Result<Lenient<ThreadPage>, StorageError> {
    let limit = limit.clamp(1, MAX_THREAD_PAGE);
    let mut skipped = Skipped::default();
    let mut threads = Vec::new();
    let mut next_cursor = None;
    let mut statement;
    let mut rows = match cursor {
        None => {
            statement = conn.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM threads WHERE project_root = ?1 AND {THREAD_LIVE} \
                 ORDER BY updated_at_ns DESC, thread_id DESC"
            ))?;
            statement.query(params![project_root])?
        }
        Some(cursor) => {
            statement = conn.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM threads WHERE project_root = ?1 AND {THREAD_LIVE} \
                 AND (updated_at_ns < ?2 OR (updated_at_ns = ?2 AND thread_id < ?3)) \
                 ORDER BY updated_at_ns DESC, thread_id DESC"
            ))?;
            statement.query(params![
                project_root,
                cursor.updated_at_ns,
                cursor.thread_id
            ])?
        }
    };
    while let Some(row) = rows.next()? {
        if threads.len() == limit {
            next_cursor = threads.last().map(|last: &ThreadRow| ThreadCursor {
                updated_at_ns: last.updated_at_ns,
                thread_id: last.thread_id.clone(),
            });
            break;
        }
        if let Some(thread) = skipped.row(thread_from_row(row).map_err(StorageError::from))? {
            threads.push(thread);
        }
    }
    Ok(skipped.finish(ThreadPage {
        threads,
        next_cursor,
    }))
}

pub(crate) fn children(conn: &Connection, thread_id: &str) -> Result<Vec<ThreadRow>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM threads WHERE thread_id <> ?1 AND {THREAD_LIVE} \
         AND (parent_thread_id = ?1 \
         OR escalation_source_run_id IN (SELECT run_id FROM thread_runs WHERE thread_id = ?1)) \
         ORDER BY created_at_ns, thread_id"
    ))?;
    let rows = statement.query_map([thread_id], thread_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn thread_of_run(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<ThreadRunRow>, StorageError> {
    let transaction = conn.unchecked_transaction()?;
    let walk = if run_tombstoned(&transaction, run_id)? {
        Walk::Top {
            root_run_id: run_id.to_owned(),
            hops: 0,
        }
    } else {
        walk(&transaction, run_id)?
    };
    transaction.commit()?;
    match walk {
        Walk::Thread(row) if thread_tombstoned(conn, &row.thread_id)? => Ok(None),
        Walk::Thread(row) => Ok(Some(row)),
        Walk::Top { .. } => Ok(None),
        Walk::Broken => Err(StorageError::Serialization(format!(
            "run parent chain has a cycle or exceeds {MAX_RUN_LINKS} links"
        ))),
    }
}

/// The thread `run_id` resolves to under the same rules as [`thread_of_run`], without
/// opening a transaction, so a caller reading a snapshot can use it. A run that names
/// no thread, or whose parent chain is broken, resolves to none.
pub(crate) fn resolve_thread_id(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<String>, StorageError> {
    if run_tombstoned(conn, run_id)? {
        return Ok(None);
    }
    Ok(match walk(conn, run_id)? {
        Walk::Thread(row) if !thread_tombstoned(conn, &row.thread_id)? => Some(row.thread_id),
        Walk::Thread(_) | Walk::Top { .. } | Walk::Broken => None,
    })
}

fn run_tombstoned(conn: &Connection, run_id: &str) -> Result<bool, StorageError> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id = ?1)")?
        .query_row([run_id], |row| row.get(0))?)
}

pub(crate) fn thread_tombstoned(conn: &Connection, thread_id: &str) -> Result<bool, StorageError> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id = ?1)")?
        .query_row([thread_id], |row| row.get(0))?)
}

pub(crate) fn runs_of_thread(
    conn: &Connection,
    thread_id: &str,
) -> Result<Vec<ThreadRunRow>, StorageError> {
    if thread_tombstoned(conn, thread_id)? {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare_cached(RUNS_OF_THREAD_SQL)?;
    let rows = statement.query_map(params![thread_id, MAX_RUN_LINKS], |row| {
        run_row(row, thread_id)
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// [`runs_of_thread`] that leaves out, and counts, a run whose row does not decode.
pub(crate) fn runs_of_thread_lenient(
    conn: &Connection,
    thread_id: &str,
) -> Result<Lenient<Vec<ThreadRunRow>>, StorageError> {
    let mut skipped = Skipped::default();
    let mut runs = Vec::new();
    if thread_tombstoned(conn, thread_id)? {
        return Ok(skipped.finish(runs));
    }
    let mut statement = conn.prepare_cached(RUNS_OF_THREAD_SQL)?;
    let mut rows = statement.query(params![thread_id, MAX_RUN_LINKS])?;
    while let Some(row) = rows.next()? {
        if let Some(run) = skipped.row(run_row(row, thread_id).map_err(StorageError::from))? {
            runs.push(run);
        }
    }
    Ok(skipped.finish(runs))
}

fn run_row(row: &Row<'_>, thread_id: &str) -> rusqlite::Result<ThreadRunRow> {
    Ok(ThreadRunRow {
        run_id: row.get(0)?,
        thread_id: thread_id.to_owned(),
        root_run_id: row.get(1)?,
        depth: depth_from(row, 2)?,
    })
}

// Seeds mirror `walk`: bindings, parentless runs named for the thread and
// the recorded root. Descendants follow both kinds of parent link.
//
// A saved context links to its children through `run_contexts`. An unsaved run is
// known only from the usage ledger, which holds one row per request, so a delegated
// run appears many times. The ledger is therefore not joined row by row: the distinct
// children of a run are listed by seeking the next larger `run_id` under its
// `parent_run_id` in `idx_usage_requests_parent_run`, so the work follows the number
// of runs, not of requests. The children of a run are queued together, in the place
// the row join queued them, so a run reached at the same depth from different roots
// keeps the root it always had.
//
// The children are handed to `json_each` as the row ids of one request of each, not as
// their ids: `json_group_array` fails the whole statement on a `run_id` stored as a BLOB,
// and the id is read back from the row, so a damaged id fails only its own row's decoding.
const RUNS_OF_THREAD_SQL: &str = "WITH RECURSIVE seed(run_id, root_run_id, depth) AS (\
             SELECT run_id, root_run_id, depth FROM thread_runs WHERE thread_id = ?1 \
             UNION SELECT run_id, run_id, 0 FROM run_contexts \
             WHERE parent_run_id IS NULL AND substr(name, 1, 5) = 'chat:' \
             AND instr(substr(name, 6), ':') > 1 \
             AND substr(name, 6 + instr(substr(name, 6), ':')) = ?1 \
             UNION SELECT root_run_id, root_run_id, 0 FROM threads \
             WHERE thread_id = ?1 AND root_run_id IS NOT NULL\
         ), tree(run_id, root_run_id, depth) AS (\
             SELECT run_id, root_run_id, depth FROM seed \
             UNION SELECT c.run_id, tree.root_run_id, tree.depth + 1 \
             FROM run_contexts c JOIN tree ON c.parent_run_id = tree.run_id \
             WHERE tree.depth < ?2 \
             UNION SELECT (SELECT u.run_id FROM usage_requests u WHERE u.rowid = child.value), \
                 tree.root_run_id, tree.depth + 1 \
             FROM tree, json_each((\
                 WITH RECURSIVE ledger_children(run_id) AS (\
                     SELECT MIN(u.run_id) FROM usage_requests u \
                     WHERE u.parent_run_id = tree.run_id \
                     UNION ALL SELECT (SELECT MIN(u.run_id) FROM usage_requests u \
                         WHERE u.parent_run_id = tree.run_id AND u.run_id > ledger_children.run_id) \
                     FROM ledger_children WHERE ledger_children.run_id IS NOT NULL\
                 ) \
                 SELECT json_group_array((SELECT u.rowid FROM usage_requests u \
                     WHERE u.parent_run_id = tree.run_id AND u.run_id = ledger_children.run_id \
                     LIMIT 1)) \
                 FROM ledger_children WHERE run_id IS NOT NULL\
             )) child \
             WHERE tree.depth < ?2\
         ) \
         SELECT run_id, root_run_id, MIN(depth) AS depth FROM tree \
         WHERE run_id NOT IN (SELECT run_id FROM run_tombstones) \
         GROUP BY run_id ORDER BY depth, run_id";

pub(crate) fn run_contexts_for(
    conn: &Connection,
    run_ids: &[String],
) -> Result<Vec<RunContextRecord>, StorageError> {
    crate::repo::run_messages::records_for(conn, &distinct_json(run_ids)?)
}

pub(crate) fn latest_ledgers(
    conn: &Connection,
    run_ids: &[String],
) -> Result<Vec<RunLedgerEntry>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT seq, run_id, body, created_at_ns FROM run_ledger WHERE seq IN (\
         SELECT MAX(seq) FROM run_ledger \
         WHERE run_id IN (SELECT value FROM json_each(?1)) \
         AND run_id NOT IN (SELECT run_id FROM run_tombstones) GROUP BY run_id) \
         ORDER BY seq",
    )?;
    let rows = statement.query_map([distinct_json(run_ids)?], crate::repo::run_ledger::from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn terminal_summaries(
    conn: &Connection,
    run_ids: &[String],
) -> Result<Vec<RunTerminalSummary>, StorageError> {
    // The header carries the count and the reason; only the last message of each run is
    // read, never the history.
    crate::repo::run_messages::read_snapshot(conn, || {
        struct Row {
            summary: RunTerminalSummary,
            body_format: i64,
        }
        let rows: Vec<Row> = {
            let mut statement = conn.prepare(
                "SELECT c.run_id, c.role, c.name, c.parent_run_id, c.terminal_phase, c.restorable, \
                 c.updated_at_ns, c.non_restorable_reason, c.message_count, c.body_format \
                 FROM json_each(?1) AS requested JOIN run_contexts c ON c.run_id = requested.value \
                 WHERE requested.value NOT IN (SELECT run_id FROM run_tombstones) \
                 ORDER BY requested.key",
            )?;
            let rows = statement.query_map([distinct_json(run_ids)?], |row| {
                Ok(Row {
                    summary: RunTerminalSummary {
                        run_id: row.get(0)?,
                        role: row.get(1)?,
                        name: row.get(2)?,
                        parent_run_id: row.get(3)?,
                        terminal_phase: row.get(4)?,
                        restorable: row.get(5)?,
                        updated_at_ns: row.get(6)?,
                        non_restorable_reason: row.get(7)?,
                        message_count: row.get::<_, i64>(8)?.max(0).unsigned_abs(),
                        final_text: None,
                    },
                    body_format: row.get(9)?,
                })
            })?;
            rows.collect::<Result<_, _>>()?
        };
        let mut summaries = Vec::with_capacity(rows.len());
        for Row {
            mut summary,
            body_format,
        } in rows
        {
            if body_format != crate::repo::run_messages::BODY_FORMAT {
                return Err(StorageError::ConversionRequired {
                    found: 0,
                    detail: "a run header is not in the current body format",
                });
            }
            if let Some(last) = summary.message_count.checked_sub(1) {
                let last =
                    usize::try_from(last).map_err(|_| StorageError::OutOfRange("message count"))?;
                let count = usize::try_from(summary.message_count)
                    .map_err(|_| StorageError::OutOfRange("message count"))?;
                let message = crate::repo::run_messages::load_messages(
                    conn,
                    &summary.run_id,
                    count,
                    last..count,
                )?;
                summary.final_text = message.first().map(String::as_str).and_then(assistant_text);
            }
            summaries.push(summary);
        }
        Ok(summaries)
    })
}

/// Keep `thread_runs` current when a context is saved. An explicit
/// `config_json.thread_id` replaces the binding; otherwise a run inherits its
/// parent's thread, or a parentless `chat:<Role>:<thread>` run roots it, without
/// replacing an existing binding. Runs under a broken parent chain stay unbound.
pub(crate) fn bind_saved_run(
    conn: &Connection,
    record: &RunContextRecord,
) -> Result<(), StorageError> {
    let explicit = configured_thread(&record.config_json);
    let parent = record.parent_run_id.as_deref();
    let (binding, replace) = match (explicit, parent) {
        (Some(thread_id), None) => ((thread_id, record.run_id.clone(), 0), true),
        (Some(thread_id), Some(parent)) => match walk(conn, parent)? {
            Walk::Thread(row) => ((thread_id, row.root_run_id, row.depth + 1), true),
            Walk::Top { root_run_id, hops } => ((thread_id, root_run_id, hops + 1), true),
            Walk::Broken => {
                warn_unbound(&record.run_id);
                return Ok(());
            }
        },
        (None, Some(parent)) => match walk(conn, parent)? {
            Walk::Thread(row) => ((row.thread_id, row.root_run_id, row.depth + 1), false),
            Walk::Top { .. } => return Ok(()),
            Walk::Broken => {
                warn_unbound(&record.run_id);
                return Ok(());
            }
        },
        (None, None) => match parse_chat_run_name(&record.name) {
            Some((_, thread_id)) => ((thread_id.to_owned(), record.run_id.clone(), 0), false),
            None => return Ok(()),
        },
    };
    let (thread_id, root_run_id, depth) = binding;
    let sql = if replace {
        "INSERT INTO thread_runs (run_id, thread_id, root_run_id, depth) VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(run_id) DO UPDATE SET thread_id = excluded.thread_id, \
         root_run_id = excluded.root_run_id, depth = excluded.depth"
    } else {
        "INSERT OR IGNORE INTO thread_runs (run_id, thread_id, root_run_id, depth) \
         VALUES (?1, ?2, ?3, ?4)"
    };
    conn.execute(sql, params![record.run_id, thread_id, root_run_id, depth])?;
    Ok(())
}

fn warn_unbound(run_id: &str) {
    tracing::warn!(run_id, "run parent chain is broken; thread binding skipped");
}

fn configured_thread(config_json: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Binding {
        #[serde(default)]
        thread_id: Option<String>,
    }
    serde_json::from_str::<Binding>(config_json)
        .ok()?
        .thread_id
        .filter(|thread_id| !thread_id.is_empty())
}

/// Where a run's ancestry leads.
enum Walk {
    /// A thread was found at the run or one of its ancestors.
    Thread(ThreadRunRow),
    /// The topmost ancestor names no thread.
    Top { root_run_id: String, hops: u32 },
    /// The chain has a cycle or exceeds [`MAX_RUN_LINKS`].
    Broken,
}

/// Follow parent links from `run_id`. At each run: its `thread_runs` binding;
/// if it has no parent, its `chat:<Role>:<thread>` name, then a thread recording
/// it as root; otherwise its parent.
fn walk(conn: &Connection, run_id: &str) -> Result<Walk, StorageError> {
    walk_counted(conn, run_id, &mut 0, false)
}

/// What the canonical run→thread rule makes of a run, for the retention closure.
pub(crate) enum CanonicalThread {
    Thread(String),
    /// The ancestry names no thread.
    None,
    /// A parent cycle, or more than [`MAX_RUN_LINKS`] links.
    Broken,
}

/// The thread [`thread_of_run`] would answer, without hiding tombstoned ones, and how
/// many links were followed (`steps`). Unlike the reader, a binding found on the way
/// does not end the walk: the whole ancestry up to its top must be acyclic and
/// within [`MAX_RUN_LINKS`], so a bound run with a self parent or a loop is `Broken`.
pub(crate) fn canonical_thread(
    conn: &Connection,
    run_id: &str,
    steps: &mut u64,
) -> Result<CanonicalThread, StorageError> {
    canonical_thread_via(conn, run_id, steps, &mut |run| ledger_parent_any(conn, run))
}

/// [`canonical_thread`] with the ledger fallback of the walk supplied by the caller
/// (the online retention closure resolves it under a budget).
pub(crate) fn canonical_thread_via<E>(
    conn: &Connection,
    run_id: &str,
    steps: &mut u64,
    ledger_parent: &mut dyn FnMut(&str) -> Result<Option<String>, E>,
) -> Result<CanonicalThread, E>
where
    E: From<StorageError> + From<rusqlite::Error>,
{
    Ok(match walk_via(conn, run_id, steps, true, ledger_parent)? {
        Walk::Thread(row) => CanonicalThread::Thread(row.thread_id),
        Walk::Top { .. } => CanonicalThread::None,
        Walk::Broken => CanonicalThread::Broken,
    })
}

fn walk_counted(
    conn: &Connection,
    run_id: &str,
    steps: &mut u64,
    validate_ancestry: bool,
) -> Result<Walk, StorageError> {
    walk_via(conn, run_id, steps, validate_ancestry, &mut |run| {
        ledger_parent_any(conn, run)
    })
}

fn walk_via<E>(
    conn: &Connection,
    run_id: &str,
    steps: &mut u64,
    validate_ancestry: bool,
    ledger_parent: &mut dyn FnMut(&str) -> Result<Option<String>, E>,
) -> Result<Walk, E>
where
    E: From<StorageError> + From<rusqlite::Error>,
{
    let mut current = run_id.to_owned();
    let mut seen = HashSet::new();
    // The first binding wins; with `validate_ancestry` the walk goes on to the top.
    let mut found: Option<ThreadRunRow> = None;
    for hops in 0..=MAX_RUN_LINKS {
        *steps += 1;
        if !seen.insert(current.clone()) {
            return Ok(Walk::Broken);
        }
        if found.is_none() {
            let bound = conn
                .prepare_cached(
                    "SELECT thread_id, root_run_id, depth FROM thread_runs WHERE run_id = ?1",
                )?
                .query_row([&current], |row| {
                    Ok((row.get::<_, String>(0)?, row.get(1)?, depth_from(row, 2)?))
                })
                .optional()?;
            if let Some((thread_id, root_run_id, depth)) = bound {
                let row = ThreadRunRow {
                    run_id: run_id.to_owned(),
                    thread_id,
                    root_run_id,
                    depth: depth.saturating_add(hops),
                };
                if !validate_ancestry {
                    return Ok(Walk::Thread(row));
                }
                found = Some(row);
            }
        }
        let (name, parent) = identity_via(conn, &current, ledger_parent)?;
        let Some(parent) = parent else {
            if let Some(row) = found {
                return Ok(Walk::Thread(row));
            }
            let named = name
                .as_deref()
                .and_then(parse_chat_run_name)
                .map(|(_, thread_id)| thread_id.to_owned());
            let thread_id = match named {
                Some(thread_id) => Some(thread_id),
                None => conn
                    .prepare_cached(
                        "SELECT thread_id FROM threads WHERE root_run_id = ?1 \
                         ORDER BY updated_at_ns DESC, thread_id LIMIT 1",
                    )?
                    .query_row([&current], |row| row.get(0))
                    .optional()?,
            };
            return Ok(match thread_id {
                Some(thread_id) => Walk::Thread(ThreadRunRow {
                    run_id: run_id.to_owned(),
                    thread_id,
                    root_run_id: current,
                    depth: hops,
                }),
                None => Walk::Top {
                    root_run_id: current,
                    hops,
                },
            });
        };
        current = parent;
    }
    Ok(Walk::Broken)
}

/// A run's saved name and parent; an unsaved run's parent comes from the usage ledger
/// through `ledger_parent`.
type Identity = (Option<String>, Option<String>);

fn identity_via<E>(
    conn: &Connection,
    run_id: &str,
    ledger_parent: &mut dyn FnMut(&str) -> Result<Option<String>, E>,
) -> Result<Identity, E>
where
    E: From<rusqlite::Error>,
{
    let saved = conn
        .prepare_cached("SELECT name, parent_run_id FROM run_contexts WHERE run_id = ?1")?
        .query_row([run_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .optional()?;
    if let Some((name, Some(parent))) = saved {
        return Ok((Some(name), Some(parent)));
    }
    let ledger_parent = ledger_parent(run_id)?;
    Ok((saved.map(|(name, _)| name), ledger_parent))
}

/// The ledger parent of an unsaved run, unbudgeted: the parent of any one row that has one.
fn ledger_parent_any(conn: &Connection, run_id: &str) -> Result<Option<String>, StorageError> {
    Ok(conn
        .prepare_cached(
            "SELECT parent_run_id FROM usage_requests \
             WHERE run_id = ?1 AND parent_run_id IS NOT NULL LIMIT 1",
        )?
        .query_row([run_id], |row| row.get(0))
        .optional()?)
}

fn distinct_json(run_ids: &[String]) -> Result<String, StorageError> {
    let mut seen = HashSet::new();
    let ids: Vec<&String> = run_ids.iter().filter(|id| seen.insert(*id)).collect();
    serde_json::to_string(&ids).map_err(|error| StorageError::Serialization(error.to_string()))
}

/// Text blocks of a message the assistant wrote.
fn assistant_text(message: &str) -> Option<String> {
    let message: serde_json::Value = serde_json::from_str(message).ok()?;
    if message.get("role")?.as_str()? != "assistant" {
        return None;
    }
    let texts: Vec<&str> = message
        .get("content")?
        .as_array()?
        .iter()
        .filter_map(|block| match block.get("type")?.as_str()? {
            "text" => block.get("text")?.as_str(),
            "anthropic" => {
                let block = block.get("block")?;
                (block.get("type")?.as_str()? == "text")
                    .then(|| block.get("text")?.as_str())
                    .flatten()
            }
            _ => None,
        })
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

fn revision_from(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    let revision: Option<i64> = row.get(index)?;
    revision
        .map(|revision| {
            u64::try_from(revision)
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, revision))
        })
        .transpose()
}

fn depth_from(row: &Row<'_>, index: usize) -> rusqlite::Result<u32> {
    let depth: i64 = row.get(index)?;
    u32::try_from(depth).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, depth))
}

fn thread_from_row(row: &Row<'_>) -> rusqlite::Result<ThreadRow> {
    let invalid = |index: usize, column: &str| {
        rusqlite::Error::InvalidColumnType(index, column.into(), rusqlite::types::Type::Text)
    };
    let lineage_kind: Option<String> = row.get(7)?;
    let lineage_kind = lineage_kind
        .map(|label| ThreadLineageKind::parse(&label).ok_or_else(|| invalid(7, "lineage_kind")))
        .transpose()?;
    let source: String = row.get(15)?;
    let source = ThreadSource::parse(&source).ok_or_else(|| invalid(15, "source"))?;
    let fork_point_context_len: Option<i64> = row.get(9)?;
    Ok(ThreadRow {
        thread_id: row.get(0)?,
        project_id: row.get(1)?,
        project_root: row.get(2)?,
        title: row.get(3)?,
        root_run_id: row.get(4)?,
        chat_role: row.get(5)?,
        parent_thread_id: row.get(6)?,
        lineage_kind,
        fork_point_run_id: row.get(8)?,
        fork_point_context_len: fork_point_context_len
            .map(|length| {
                u64::try_from(length)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(9, length))
            })
            .transpose()?,
        escalation_source_run_id: row.get(10)?,
        archived: row.get(11)?,
        superseded: row.get(12)?,
        archived_at_ns: row.get(16)?,
        pinned: row.get(17)?,
        archive_revision: revision_from(row, 18)?,
        pin_revision: revision_from(row, 19)?,
        created_at_ns: row.get(13)?,
        updated_at_ns: row.get(14)?,
        source,
    })
}

#[cfg(test)]
#[path = "threads_tests.rs"]
mod tests;
