//! SQL and row decoding of the cloud environment use records (`v133.sql`): one row per
//! incarnation, inserted once and then updated in place.

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{
    env_name_is_valid, generation, id, immediate, incarnation_row, int, latest_epoch, nameable,
    rows, text,
};
use crate::StorageError;
use crate::cloud_ledger::{
    EnvUse, EnvUseRead, EnvUseRefusal, Epoch, HoldKind, IncarnationRead, NewEnvUse, ProviderTag,
    SavedHold, UseBasis,
};

const USE_COLUMNS: &str = "thread_id, incarnation, provider, env_name, last_used_at_ns, basis, \
    hold_kind, hold_call_id, hold_since_ns, epoch";
const CALL_ID_MAX_CHARS: usize = 256;

impl UseBasis {
    fn as_str(self) -> &'static str {
        match self {
            Self::Use => "use",
            Self::Restore => "restore",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "use" => Some(Self::Use),
            "restore" => Some(Self::Restore),
            _ => None,
        }
    }
}

impl HoldKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unfinished => "unfinished",
            Self::Unsettled => "unsettled",
            Self::Unstated => "unstated",
            Self::GateUnreadable => "gate_unreadable",
            Self::GateMissing => "gate_missing",
            Self::Contradictory => "contradictory",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "unfinished" => Some(Self::Unfinished),
            "unsettled" => Some(Self::Unsettled),
            "unstated" => Some(Self::Unstated),
            "gate_unreadable" => Some(Self::GateUnreadable),
            "gate_missing" => Some(Self::GateMissing),
            "contradictory" => Some(Self::Contradictory),
            _ => None,
        }
    }
}

/// Whether a stored hold would decode again.
fn hold_is_valid(hold: &SavedHold) -> bool {
    match &hold.call_id {
        Some(call_id) => !call_id.is_empty() && call_id.chars().count() <= CALL_ID_MAX_CHARS,
        None => hold.kind != HoldKind::Unfinished,
    }
}

/// Saves the last use and the hold of an incarnation. Every write commits with
/// `synchronous=FULL`: a lost use time or hold would let an environment be destroyed early.
pub(crate) fn record_env_use(
    conn: &Connection,
    new: &NewEnvUse,
) -> Result<Result<EnvUse, EnvUseRefusal>, StorageError> {
    // A record that would not decode again must not be written.
    if new.hold.as_ref().is_some_and(|hold| !hold_is_valid(hold)) {
        return Err(StorageError::OutOfRange("cloud environment use hold"));
    }
    // The setting cannot be changed inside a transaction.
    let previous: i64 = conn.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    let recorded = write(conn, new);
    if let Err(error) = conn.pragma_update(None, "synchronous", previous) {
        tracing::warn!(%error, "cloud environment use retained FULL synchronous mode");
    }
    recorded
}

fn write(
    conn: &Connection,
    new: &NewEnvUse,
) -> Result<Result<EnvUse, EnvUseRefusal>, StorageError> {
    let tx = immediate(conn)?;
    #[cfg(test)]
    observed::record(&tx)?;
    match latest_epoch(&tx)? {
        None => return Ok(Err(EnvUseRefusal::NoRestore)),
        Some(latest) if latest != new.epoch => return Ok(Err(EnvUseRefusal::StaleEpoch)),
        Some(_) => {}
    }
    let found = match incarnation_row(&tx, &new.thread_id, new.incarnation)? {
        None => return Ok(Err(EnvUseRefusal::NoIncarnation)),
        Some(IncarnationRead::Unreadable { .. }) => {
            return Ok(Err(EnvUseRefusal::IncarnationUnreadable));
        }
        Some(IncarnationRead::Readable(found)) => found,
    };
    let stored = tx
        .query_row(
            &format!(
                "SELECT {USE_COLUMNS} FROM cloud_env_uses WHERE thread_id=?1 AND incarnation=?2"
            ),
            params![new.thread_id, new.incarnation],
            read_use,
        )
        .optional()?;
    let (last_used_at_ns, basis) = match &stored {
        None => (new.last_used_at_ns, new.basis),
        Some(EnvUseRead::Readable(stored))
            if stored.provider == found.provider && stored.env_name == found.env_name =>
        {
            let basis = match stored.basis {
                UseBasis::Use => UseBasis::Use,
                UseBasis::Restore => new.basis,
            };
            (stored.last_used_at_ns.max(new.last_used_at_ns), basis)
        }
        // A row that cannot be read, or names another environment, is never overwritten.
        Some(_) => return Ok(Err(EnvUseRefusal::Unreadable)),
    };
    let record = EnvUse {
        thread_id: found.thread_id,
        incarnation: found.incarnation,
        provider: found.provider,
        env_name: found.env_name,
        last_used_at_ns,
        basis,
        hold: new.hold.clone(),
        epoch: new.epoch,
    };
    let sql = if stored.is_none() {
        format!(
            "INSERT INTO cloud_env_uses({USE_COLUMNS}) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)"
        )
    } else {
        "UPDATE cloud_env_uses SET last_used_at_ns=?5, basis=?6, hold_kind=?7, \
         hold_call_id=?8, hold_since_ns=?9, epoch=?10 \
         WHERE thread_id=?1 AND incarnation=?2 AND provider=?3 AND env_name=?4"
            .to_owned()
    };
    tx.execute(
        &sql,
        params![
            record.thread_id,
            record.incarnation,
            record.provider.as_str(),
            record.env_name,
            record.last_used_at_ns,
            record.basis.as_str(),
            record.hold.as_ref().map(|hold| hold.kind.as_str()),
            record
                .hold
                .as_ref()
                .and_then(|hold| hold.call_id.as_deref()),
            record.hold.as_ref().map(|hold| hold.since_ns),
            record.epoch.0,
        ],
    )?;
    tx.commit()?;
    Ok(Ok(record))
}

/// Every use record, each decoded on its own.
pub(crate) fn all_env_uses(conn: &Connection) -> Result<Vec<EnvUseRead>, StorageError> {
    rows(
        conn,
        &format!("SELECT {USE_COLUMNS} FROM cloud_env_uses ORDER BY thread_id, incarnation"),
        [],
        read_use,
    )
}

/// `None` when the three hold columns do not make a hold or the absence of one.
fn read_hold(row: &Row<'_>) -> rusqlite::Result<Option<Option<SavedHold>>> {
    let null = |index| Ok::<_, rusqlite::Error>(row.get_ref(index)? == ValueRef::Null);
    if null(6)? && null(7)? && null(8)? {
        return Ok(Some(None));
    }
    let call_id = if null(7)? {
        Some(None)
    } else {
        text(row, 7)?.map(|call_id| Some(call_id.to_owned()))
    };
    Ok(
        match (
            text(row, 6)?.and_then(HoldKind::parse),
            call_id,
            int(row, 8)?,
        ) {
            (Some(kind), Some(call_id), Some(since_ns)) => Some(SavedHold {
                kind,
                call_id,
                since_ns,
            })
            .filter(hold_is_valid)
            .map(Some),
            _ => None,
        },
    )
}

fn read_use(row: &Row<'_>) -> rusqlite::Result<EnvUseRead> {
    let thread_id = nameable(row, 0)?;
    let incarnation = generation(row, 1)?;
    let provider = text(row, 2)?.and_then(ProviderTag::parse);
    let env_name = text(row, 3)?.filter(|name| env_name_is_valid(name));
    let decoded = (
        int(row, 4)?,
        text(row, 5)?.and_then(UseBasis::parse),
        read_hold(row)?,
        id(row, 9)?,
    );
    Ok(
        match (thread_id, incarnation, provider, env_name, decoded) {
            (
                Some(thread_id),
                Some(incarnation),
                Some(provider),
                Some(env_name),
                (Some(last_used_at_ns), Some(basis), Some(hold), Some(epoch)),
            ) => EnvUseRead::Readable(EnvUse {
                thread_id,
                incarnation,
                provider,
                env_name: env_name.to_owned(),
                last_used_at_ns,
                basis,
                hold,
                epoch: Epoch(epoch),
            }),
            (thread_id, incarnation, provider, env_name, _) => EnvUseRead::Unreadable {
                thread_id,
                incarnation,
                provider,
                env_name: env_name.map(str::to_owned),
            },
        },
    )
}

/// The `synchronous` value inside each write transaction of this thread, for tests.
#[cfg(test)]
pub(super) mod observed {
    use std::cell::RefCell;

    use rusqlite::Connection;

    use crate::StorageError;

    thread_local! {
        static SYNCHRONOUS: RefCell<Vec<i64>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn record(conn: &Connection) -> Result<(), StorageError> {
        let value = conn.pragma_query_value(None, "synchronous", |row| row.get(0))?;
        SYNCHRONOUS.with_borrow_mut(|seen| seen.push(value));
        Ok(())
    }

    /// Takes what was seen since the last call.
    pub(in super::super) fn take() -> Vec<i64> {
        SYNCHRONOUS.take()
    }
}
