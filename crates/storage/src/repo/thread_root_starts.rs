//! How each conversation root began, recorded before the run was published (migration v119).

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::StorageError;
use crate::lenient::{Lenient, Skipped};
use crate::thread_root_start::ThreadRootStart;

/// The caller owns the transaction, so the record commits with the input that started the root.
pub(crate) fn insert(conn: &Connection, start: &ThreadRootStart) -> Result<(), StorageError> {
    conn.execute(
        "INSERT OR IGNORE INTO thread_root_starts(run_id, thread_id, intake_generation, created_at_ns) \
         VALUES (?1, ?2, ?3, ?4)",
        params![
            start.run_id,
            start.thread_id,
            start.intake_generation,
            start.created_at_ns
        ],
    )?;
    Ok(())
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadRootStart> {
    Ok(ThreadRootStart {
        run_id: row.get(0)?,
        thread_id: row.get(1)?,
        intake_generation: row.get(2)?,
        created_at_ns: row.get(3)?,
    })
}

/// The recorded roots of a thread in the order they were recorded.
pub(crate) fn starts_of(
    conn: &Connection,
    thread_id: &str,
) -> Result<Vec<ThreadRootStart>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT run_id, thread_id, intake_generation, created_at_ns FROM thread_root_starts \
         WHERE thread_id = ?1 ORDER BY rowid",
    )?;
    let rows = statement.query_map([thread_id], row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn start_of(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<ThreadRootStart>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT run_id, thread_id, intake_generation, created_at_ns FROM thread_root_starts \
             WHERE run_id = ?1",
            [run_id],
            row,
        )
        .optional()?)
}

/// The runs recorded as new roots of each of `thread_ids`, in no particular order, without the
/// rows that do not decode (counted). One statement serves a page of threads.
pub(crate) fn starts_of_threads_lenient(
    conn: &Connection,
    thread_ids: &[String],
) -> Result<Lenient<HashMap<String, Vec<String>>>, StorageError> {
    let ids = serde_json::to_string(thread_ids)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let mut skipped = Skipped::default();
    let mut found: HashMap<String, Vec<String>> = HashMap::new();
    let mut statement = conn.prepare_cached(
        "SELECT thread_id, run_id FROM thread_root_starts \
         WHERE thread_id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = statement.query([ids])?;
    while let Some(row) = rows.next()? {
        let decoded: rusqlite::Result<(String, String)> = (|| Ok((row.get(0)?, row.get(1)?)))();
        if let Some((thread, run)) = skipped.row(decoded.map_err(StorageError::from))? {
            found.entry(thread).or_default().push(run);
        }
    }
    Ok(skipped.finish(found))
}
