//! The comment ledger's transactions. The permit is the only gate: it repairs what it can and
//! commits those repairs before it refuses anything.

use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, Transaction, TransactionBehavior, params};

use crate::StorageError;
use crate::github_comment::*;
use crate::github_notice::{GithubItemKind, GithubRowDiagnostic};
use crate::repo::github_binding;

/// The text of a column; `None` for anything else.
fn text(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok().map(str::to_owned),
        _ => None,
    })
}

fn integer(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<i64>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Integer(value) => Some(value),
        _ => None,
    })
}

/// The target and the digest of a row whose columns start at `first`: `repo`, `kind`,
/// `number`, `body_sha256`. Each is read on its own, so one damaged half keeps the other.
fn keys(row: &Row<'_>, first: usize) -> rusqlite::Result<(Option<CommentTarget>, Option<String>)> {
    let repo = text(row, first)?;
    let kind = text(row, first + 1)?.and_then(|kind| GithubItemKind::parse(&kind));
    let number = integer(row, first + 2)?.and_then(|number| u32::try_from(number).ok());
    let target = match (repo, kind, number) {
        (Some(repo), Some(kind), Some(number)) => Some(CommentTarget { repo, kind, number }),
        _ => None,
    };
    let digest = text(row, first + 3)?.filter(|digest| is_body_sha256(digest));
    Ok((target.filter(CommentTarget::is_valid), digest))
}

// What a row may be repaired for, over `?1` (the core epoch) and `?2` (now).
const ORPHANED: &str = "state = 'sending' AND core_epoch IS NOT ?1";
const UNREADABLE_STATE: &str =
    "typeof(state) <> 'text' OR state NOT IN ('sending', 'posted', 'not_sent', 'unknown')";
const UNREADABLE_TIME: &str = "typeof(started_at) <> 'integer' OR started_at > ?2";

/// `sending` rows of another core will never be settled by it. Returns how many.
fn settle_orphans(conn: &Connection, core_epoch: &str, now_ms: i64) -> Result<usize, StorageError> {
    Ok(conn.execute(
        &format!(
            "UPDATE github_comment_attempts SET state = 'unknown', settled_at = ?2 WHERE {ORPHANED}"
        ),
        params![core_epoch, now_ms],
    )?)
}

/// Orphans become `unknown`; so does a state that cannot be read, and a time that cannot be
/// read or lies ahead counts from now, so that a damaged row never frees a slot.
/// Returns how many rows were repaired: a row with two damaged columns counts once.
fn repair(conn: &Connection, permit: &CommentPermit) -> Result<usize, StorageError> {
    let rows: i64 = conn.query_row(
        &format!(
            "SELECT count(*) FROM github_comment_attempts \
             WHERE ({ORPHANED}) OR ({UNREADABLE_STATE}) OR ({UNREADABLE_TIME})"
        ),
        params![permit.core_epoch, permit.now_ms],
        |row| row.get(0),
    )?;
    settle_orphans(conn, &permit.core_epoch, permit.now_ms)?;
    conn.execute(
        &format!("UPDATE github_comment_attempts SET state = 'unknown' WHERE {UNREADABLE_STATE}"),
        [],
    )?;
    conn.execute(
        &format!("UPDATE github_comment_attempts SET started_at = ?2 WHERE {UNREADABLE_TIME}"),
        params![permit.core_epoch, permit.now_ms],
    )?;
    Ok(usize::try_from(rows).unwrap_or(usize::MAX))
}

fn prune(conn: &Connection, now_ms: i64) -> Result<(), StorageError> {
    let mut statement = conn.prepare(
        "SELECT rowid, repo, kind, number, body_sha256 FROM github_comment_attempts \
         WHERE state IN ('posted', 'not_sent') AND ?1 - started_at > ?2",
    )?;
    let mut rows = statement.query(params![now_ms, GITHUB_COMMENT_PRUNE_AFTER_MS])?;
    let mut old = Vec::new();
    while let Some(row) = rows.next()? {
        if let (Some(_), Some(_)) = keys(row, 1)? {
            old.push(row.get::<_, i64>(0)?);
        }
    }
    drop(rows);
    for rowid in old {
        conn.execute(
            "DELETE FROM github_comment_attempts WHERE rowid = ?1",
            [rowid],
        )?;
    }
    Ok(())
}

/// What the rows that cannot be read stop for this permit.
fn damage(conn: &Connection, permit: &CommentPermit) -> Result<Option<Scope>, StorageError> {
    let mut statement =
        conn.prepare("SELECT repo, kind, number, body_sha256 FROM github_comment_attempts")?;
    let mut rows = statement.query([])?;
    let (mut target_blocked, mut body_blocked) = (false, false);
    while let Some(row) = rows.next()? {
        match keys(row, 0)? {
            (None, None) => return Ok(Some(Scope::All)),
            (Some(target), None) => target_blocked |= target == permit.target,
            (None, Some(digest)) => body_blocked |= digest == permit.body_sha256,
            (Some(_), Some(_)) => {}
        }
    }
    Ok(if target_blocked {
        Some(Scope::Target)
    } else if body_blocked {
        Some(Scope::Body)
    } else {
        None
    })
}

fn judge(conn: &Connection, permit: &CommentPermit) -> Result<PermitOutcome, StorageError> {
    if !github_binding::expect_current(conn, &permit.expect)?
        || permit
            .viewer_fence
            .as_ref()
            .is_some_and(|fence| !fence.holds())
    {
        return Ok(PermitOutcome::NotCurrent);
    }
    if let Some(scope) = damage(conn, permit)? {
        return Ok(PermitOutcome::Damaged(scope));
    }
    let busy: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM github_comment_attempts WHERE state = 'sending')",
        [],
        |row| row.get(0),
    )?;
    if busy {
        return Ok(PermitOutcome::Busy);
    }
    let target = &permit.target;
    let duplicate: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM github_comment_attempts WHERE state = 'unknown' \
         AND repo = ?1 AND kind = ?2 AND number = ?3 AND body_sha256 = ?4)",
        params![
            target.repo,
            target.kind.as_str(),
            target.number,
            permit.body_sha256
        ],
        |row| row.get(0),
    )?;
    if duplicate {
        return Ok(PermitOutcome::Duplicate);
    }
    // Every row counts: any binding, any state, damaged ones too.
    let used: i64 = conn.query_row(
        "SELECT count(*) FROM github_comment_attempts WHERE ?1 - started_at < ?2",
        params![permit.now_ms, GITHUB_COMMENT_WINDOW_MS],
        |row| row.get(0),
    )?;
    if used >= i64::from(permit.cap.min(GITHUB_COMMENT_MAX_PER_HOUR)) {
        return Ok(PermitOutcome::CapReached);
    }
    Ok(PermitOutcome::Permitted)
}

pub(crate) fn permit(conn: &Connection, permit: &CommentPermit) -> Result<PermitTx, StorageError> {
    permit.validate()?;
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let repaired = repair(&transaction, permit)?;
    prune(&transaction, permit.now_ms)?;
    let outcome = judge(&transaction, permit)?;
    if outcome == PermitOutcome::Permitted {
        transaction.execute(
            "INSERT INTO github_comment_attempts \
             (attempt_id, binding_key, generation, config_revision, repo, kind, number, \
              body_sha256, state, core_epoch, started_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'sending', ?9, ?10)",
            params![
                permit.attempt_id,
                permit.expect.binding_key,
                permit.expect.generation,
                permit.expect.config_revision,
                permit.target.repo,
                permit.target.kind.as_str(),
                permit.target.number,
                permit.body_sha256,
                permit.core_epoch,
                permit.now_ms,
            ],
        )?;
    }
    transaction.commit()?;
    let diagnostics = (repaired > 0)
        .then_some(GithubRowDiagnostic {
            code: GithubRowDiagnostic::COMMENT_ROW_REPAIRED,
            binding: None,
            rows: repaired,
        })
        .into_iter()
        .collect();
    Ok(PermitTx {
        outcome,
        diagnostics,
    })
}

pub(crate) fn settle(
    conn: &Connection,
    attempt_id: &str,
    core_epoch: &str,
    result: CommentResult,
    now_ms: i64,
) -> Result<(), StorageError> {
    let settled = conn.execute(
        "UPDATE github_comment_attempts SET state = ?1, settled_at = ?2 \
         WHERE attempt_id = ?3 AND state = 'sending' AND core_epoch = ?4",
        params![result.state().as_str(), now_ms, attempt_id, core_epoch],
    )?;
    if settled == 0 {
        return Err(StorageError::LaneDeliveryConflict("attempt_not_sending"));
    }
    Ok(())
}

pub(crate) fn settle_orphaned(
    conn: &Connection,
    core_epoch: &str,
    now_ms: i64,
) -> Result<usize, StorageError> {
    settle_orphans(conn, core_epoch, now_ms)
}

pub(crate) fn attempts(conn: &Connection) -> Result<Vec<CommentAttempt>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT attempt_id, binding_key, repo, kind, number, body_sha256, state, core_epoch, \
         started_at, settled_at FROM github_comment_attempts ORDER BY rowid",
    )?;
    let attempts = statement
        .query_map([], |row| {
            let (target, body_sha256) = keys(row, 2)?;
            Ok(CommentAttempt {
                attempt_id: text(row, 0)?,
                binding_key: text(row, 1)?,
                target,
                body_sha256,
                state: text(row, 6)?.and_then(|state| CommentState::parse(&state)),
                core_epoch: text(row, 7)?,
                started_at: integer(row, 8)?,
                settled_at: integer(row, 9)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(attempts)
}
