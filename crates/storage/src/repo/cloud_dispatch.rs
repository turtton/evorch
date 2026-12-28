//! SQL and row decoding of the cloud dispatch journal (`v127.sql`).

use rusqlite::{Connection, Row, Transaction, TransactionBehavior, params};

use crate::StorageError;
use crate::cloud_ledger::{CloudDispatch, CloudDispatchRead, DispatchRefusal, NewCloudDispatch};

#[cfg(test)]
mod tests;

const ID_MAX_CHARS: usize = 256;
const ENV_ID_MAX_CHARS: usize = 1024;

const COLUMNS: &str = "record_id, run_id, interruption, call_id, parent_call_id, tool, env_id, \
    incarnation, recorded_at_ns";

/// Commits held by tests, by record ID, so that tests of one process do not meet.
#[cfg(any(test, feature = "test-support"))]
static HOLDS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Barrier>>>,
> = std::sync::LazyLock::new(Default::default);

/// Test hook: the writer waits twice on `barrier` after it inserted the row of `record_id`
/// and before the commit, once to meet the test and once to part from it.
#[cfg(any(test, feature = "test-support"))]
pub fn hold_dispatch_commit(record_id: &str, barrier: std::sync::Arc<std::sync::Barrier>) {
    HOLDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(record_id.to_owned(), barrier);
}

#[cfg(any(test, feature = "test-support"))]
fn wait_before_commit(record_id: &str) {
    let barrier = HOLDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(record_id);
    if let Some(barrier) = barrier {
        barrier.wait();
        barrier.wait();
    }
}

/// `Ok` after the commit. The checks and the insert share one `IMMEDIATE` transaction.
pub(crate) fn record_dispatch(
    conn: &Connection,
    new: &NewCloudDispatch,
) -> Result<Result<(), DispatchRefusal>, StorageError> {
    let incarnation = match validated(new) {
        Ok(incarnation) => incarnation,
        Err(field) => return Ok(Err(DispatchRefusal::Invalid(field))),
    };
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let recorded: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM cloud_dispatches WHERE record_id=?1
           OR (run_id=?2 AND interruption=?3 AND call_id=?4))",
        params![new.record_id, new.run_id, new.interruption, new.call_id],
        |row| row.get(0),
    )?;
    if recorded {
        return Ok(Err(DispatchRefusal::Duplicate));
    }
    tx.execute(
        &format!("INSERT INTO cloud_dispatches({COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)"),
        params![
            new.record_id,
            new.run_id,
            new.interruption,
            new.call_id,
            new.parent_call_id,
            new.tool,
            new.env_id,
            incarnation,
            new.at_ns,
        ],
    )?;
    #[cfg(any(test, feature = "test-support"))]
    wait_before_commit(&new.record_id);
    tx.commit()?;
    Ok(Ok(()))
}

/// Every row of the run; a row that does not decode does not stop the others.
pub(crate) fn dispatches_of_run(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<CloudDispatchRead>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM cloud_dispatches WHERE run_id=?1 ORDER BY recorded_at_ns, record_id"
    ))?;
    let rows = statement
        .query_map([run_id], read_dispatch)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The incarnation as SQLite holds it, or the name of the first field out of bounds.
fn validated(new: &NewCloudDispatch) -> Result<i64, &'static str> {
    if !is_record_id(&new.record_id) {
        return Err("record_id");
    }
    for (field, value) in [
        ("run_id", &new.run_id),
        ("interruption", &new.interruption),
        ("call_id", &new.call_id),
        ("tool", &new.tool),
    ] {
        if !fits(value, ID_MAX_CHARS) {
            return Err(field);
        }
    }
    if new
        .parent_call_id
        .as_deref()
        .is_some_and(|parent| !fits(parent, ID_MAX_CHARS))
    {
        return Err("parent_call_id");
    }
    if !fits(&new.env_id, ENV_ID_MAX_CHARS) {
        return Err("env_id");
    }
    i64::try_from(new.incarnation).map_err(|_| "incarnation")
}

/// The `CHECK` of the column: SQLite's `length` counts the characters before the first NUL.
fn fits(value: &str, max_chars: usize) -> bool {
    let chars = value.chars().take_while(|c| *c != '\0').count();
    (1..=max_chars).contains(&chars)
}

/// The shape of a lowercase hyphenated UUID.
fn is_record_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

fn read_dispatch(row: &Row<'_>) -> rusqlite::Result<CloudDispatchRead> {
    // A value of another type, or text that is not UTF-8, makes only its row unreadable.
    let text = |index| -> rusqlite::Result<Option<String>> {
        Ok(row.get_ref(index)?.as_str().ok().map(str::to_owned))
    };
    let int = |index| -> rusqlite::Result<Option<i64>> { Ok(row.get_ref(index)?.as_i64().ok()) };
    let record_id = text(0)?.filter(|id| is_record_id(id));
    let parent_call_id = row
        .get_ref(4)?
        .as_str_or_null()
        .ok()
        .map(|parent| parent.map(str::to_owned));
    let decoded = (|| {
        Some(NewCloudDispatch {
            record_id: record_id.clone()?,
            run_id: text(1).ok()??,
            interruption: text(2).ok()??,
            call_id: text(3).ok()??,
            parent_call_id: parent_call_id?,
            tool: text(5).ok()??,
            env_id: text(6).ok()??,
            incarnation: u64::try_from(int(7).ok()??).ok()?,
            at_ns: int(8).ok()??,
        })
    })();
    Ok(match decoded.filter(|row| validated(row).is_ok()) {
        Some(row) => CloudDispatchRead::Readable(CloudDispatch {
            record_id: row.record_id,
            run_id: row.run_id,
            interruption: row.interruption,
            call_id: row.call_id,
            parent_call_id: row.parent_call_id,
            tool: row.tool,
            env_id: row.env_id,
            incarnation: row.incarnation,
            recorded_at_ns: row.at_ns,
        }),
        None => CloudDispatchRead::Unreadable { record_id },
    })
}
