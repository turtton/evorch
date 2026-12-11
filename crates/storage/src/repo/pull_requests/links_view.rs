//! The links of a thread for display: one read of the newest links with the facts that say
//! what each pull request is doing, and the detail of the one link the display focuses.

use rusqlite::{Connection, Row, params};

use super::{LINK_COLUMNS, check_id, lifecycle, link_from_row, snapshots};
use crate::StorageError;
use crate::pull_requests::{
    DisplayTitle, LinkFocusRead, LinkSummaryRow, PullRequestCheck, PullRequestState,
    ThreadLinksView,
};

/// Columns after the link's own ones: the snapshot's `state`, whether the newest attempt
/// failed, `title`, `checks_json` (a confirmed open pull request only) and `checks_complete`.
const FACT_COLUMNS: &str = "s.state, s.last_error_kind IS NOT NULL, s.title, \
    CASE WHEN s.state = 'open' THEN s.checks_json END, s.checks_complete";
const FACT_AT: usize = 13;

/// Keeps a value that cannot be decoded out of the summary and records that, instead of
/// failing the read of the other links. Any other failure is returned.
fn soft<T>(result: rusqlite::Result<T>, unreadable: &mut bool) -> rusqlite::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            let error = StorageError::Sqlite(error);
            if error.is_data_decode_error() {
                *unreadable = true;
                return Ok(None);
            }
            match error {
                StorageError::Sqlite(error) => Err(error),
                _ => unreachable!("the error was just wrapped as a SQLite error"),
            }
        }
    }
}

fn cut(title: &str, max_bytes: usize) -> String {
    let mut end = title.len().min(max_bytes);
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    title[..end].to_owned()
}

fn summarize(row: &Row<'_>, title_max_bytes: usize) -> rusqlite::Result<LinkSummaryRow> {
    let link = link_from_row(row)?;
    let mut unreadable = false;
    let state = match soft(row.get::<_, Option<String>>(FACT_AT), &mut unreadable)?.flatten() {
        None => None,
        Some(label) => {
            let parsed = PullRequestState::parse(&label);
            unreadable |= parsed.is_none();
            parsed
        }
    };
    let fetch_failed = soft(row.get::<_, bool>(FACT_AT + 1), &mut unreadable)?.unwrap_or(false);
    let title = soft(row.get::<_, Option<String>>(FACT_AT + 2), &mut unreadable)?
        .flatten()
        .and_then(|raw| DisplayTitle::from_untrusted(&raw))
        .map(|title| cut(title.as_str(), title_max_bytes));
    let checks = match soft(row.get::<_, Option<String>>(FACT_AT + 3), &mut unreadable)?.flatten() {
        None => None,
        Some(json) => match serde_json::from_str::<Vec<PullRequestCheck>>(&json) {
            Ok(checks) => {
                let complete = soft(row.get::<_, Option<bool>>(FACT_AT + 4), &mut unreadable)?
                    .flatten()
                    .unwrap_or(false);
                Some((checks, complete))
            }
            Err(_) => {
                unreadable = true;
                None
            }
        },
    };
    Ok(LinkSummaryRow {
        link,
        title,
        state,
        fetch_failed,
        checks,
        unreadable,
    })
}

fn select_sql(extra: &str, order_limit: &str) -> String {
    let columns = LINK_COLUMNS
        .split(',')
        .map(|column| format!("l.{}", column.trim()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT {columns}, {FACT_COLUMNS} FROM thread_pull_requests AS l \
         LEFT JOIN pull_request_snapshots AS s ON s.provider = l.provider AND s.host = l.host \
            AND s.repository = l.repository AND s.number = l.number \
         WHERE l.thread_id = ?1 AND l.superseded_at_ns IS NULL {extra} {order_limit}"
    )
}

pub(crate) fn read(
    conn: &Connection,
    thread_id: &str,
    focus_revision: Option<u64>,
    limit: usize,
    title_max_bytes: usize,
) -> Result<ThreadLinksView, StorageError> {
    check_id("thread_id", thread_id)?;
    let limit = limit.max(1);
    let sql_limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let tx = conn.unchecked_transaction()?;
    let (lifecycle_revision, transition_seq) = lifecycle(&tx, thread_id)?;
    let total: u64 = tx.query_row(
        "SELECT COUNT(*) FROM thread_pull_requests WHERE thread_id = ?1 AND superseded_at_ns IS NULL",
        [thread_id],
        |row| row.get(0),
    )?;
    let mut links: Vec<LinkSummaryRow> = tx
        .prepare(&select_sql("", "ORDER BY l.link_id DESC LIMIT ?2"))?
        .query_map(params![thread_id, sql_limit], |row| {
            summarize(row, title_max_bytes)
        })?
        .collect::<Result<_, _>>()
        .map_err(StorageError::from)?;
    // A confirmed open pull request outside the window still takes the last place of it: it
    // is the one a person most likely still works on.
    let outside = u64::try_from(links.len()).unwrap_or(u64::MAX) < total;
    if outside
        && !links
            .iter()
            .any(|row| row.state == Some(PullRequestState::Open))
        && let Some(oldest) = links.last().map(|row| row.link.link_id)
    {
        let found: Option<LinkSummaryRow> = tx
            .prepare(&select_sql(
                "AND l.link_id < ?2 AND s.state = 'open'",
                "ORDER BY l.link_id DESC LIMIT 1",
            ))?
            .query_map(params![thread_id, oldest], |row| {
                summarize(row, title_max_bytes)
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)?
            .pop();
        if let Some(found) = found {
            links.pop();
            links.push(found);
        }
    }
    let focus_index = focus_revision
        .and_then(|revision| {
            links
                .iter()
                .position(|row| row.link.link_revision == revision)
        })
        .or_else(|| {
            links
                .iter()
                .position(|row| row.state == Some(PullRequestState::Open))
        })
        .or(if links.is_empty() { None } else { Some(0) });
    let focus = match focus_index {
        None => None,
        Some(index) => {
            let key = links[index].link.key.clone();
            let link_revision = links[index].link.link_revision;
            let mut unreadable = false;
            let snapshot = decode_soft(snapshots::get(&tx, &key), &mut unreadable)?.flatten();
            let auto_fix = decode_soft(
                crate::repo::pull_request_auto_fix::state(&tx, &key),
                &mut unreadable,
            )?;
            let local_head = decode_soft(
                super::local_head_at(&tx, thread_id, link_revision),
                &mut unreadable,
            )?
            .flatten();
            links[index].unreadable |= unreadable;
            Some(LinkFocusRead {
                link_revision,
                local_head,
                snapshot,
                auto_fix,
            })
        }
    };
    Ok(ThreadLinksView {
        lifecycle_revision,
        transition_seq,
        total,
        links,
        focus,
    })
}

/// The same rule as [`soft`] for the reads that already return a [`StorageError`].
fn decode_soft<T>(
    result: Result<T, StorageError>,
    unreadable: &mut bool,
) -> Result<Option<T>, StorageError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_data_decode_error() => {
            *unreadable = true;
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
