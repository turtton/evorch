//! SQL and row decoding of the cloud destroy and end records (`v126.sql`, `v133.sql`,
//! `v139.sql`).

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{
    client_id_is_valid, env_name_is_valid, exists, generation, id, immediate, incarnation_row, int,
    latest_epoch, nameable, random_u64, record_outcome_in, rows, start_row, text, unused_id,
};
use crate::StorageError;
use crate::cloud_ledger::{
    CloudBindingRead, CloudOwnership, DestroyOrigin, DestroyOutcomeRead, DestroyOutcomeRefusal,
    DestroyOutcomeTag, DestroyRead, DestroyRecord, DestroyRefusal, DestroyTarget, EndCause, EnvEnd,
    EnvEndRead, EnvEndRefusal, Epoch, Incarnation, IncarnationRead, LedgerNames, NewCloudDestroy,
    NewEnvEnd, OutcomeRefusal, ProviderTag, StartKey, StartKindTag, StartOutcomeTag, StartRead,
    WaiverProvenance, WaiverSurface, WakeAbsentRefusal,
};
use crate::repo::cloud_environments;

pub(super) const DESTROY_COLUMNS: &str = "op_id, form, provider, env_name, thread_id, \
    incarnation, origin, surface, client_id, epoch, recorded_at_ns, host_cause";
pub(super) const DESTROY_OUTCOME_COLUMNS: &str = "op_id, outcome, at_ns";
const END_COLUMNS: &str = "provider, env_name, thread_id, incarnation, cause, epoch, at_ns";
/// The tables that hold the name of an environment.
const NAMED_TABLES: [&str; 5] = [
    "cloud_incarnations",
    "cloud_start_ops",
    "cloud_destroy_ops",
    "cloud_env_ends",
    "cloud_env_uses",
];

impl DestroyOutcomeTag {
    fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::NotFound => "not_found",
            Self::NotConfirmed => "not_confirmed",
            Self::Unknown => "unknown",
            Self::NotSent => "not_sent",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "confirmed" => Some(Self::Confirmed),
            "not_found" => Some(Self::NotFound),
            "not_confirmed" => Some(Self::NotConfirmed),
            "unknown" => Some(Self::Unknown),
            "not_sent" => Some(Self::NotSent),
            _ => None,
        }
    }
}

impl EndCause {
    fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::NotFound => "not_found",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "absent" => Some(Self::Absent),
            "not_found" => Some(Self::NotFound),
            _ => None,
        }
    }
}

/// Records a destroy before it is sent. A human's destroy is a new operation every time; the
/// host's own is recorded once per environment.
pub(crate) fn record_destroy(
    conn: &Connection,
    destroy: &NewCloudDestroy,
) -> Result<Result<DestroyRecord, DestroyRefusal>, StorageError> {
    // A record that would not decode again must not be written.
    if let DestroyOrigin::Human(by) = &destroy.origin
        && !client_id_is_valid(&by.client_id)
    {
        return Err(StorageError::OutOfRange("cloud destroy client_id"));
    }
    let tx = immediate(conn)?;
    match latest_epoch(&tx)? {
        None => return Ok(Err(DestroyRefusal::NoRestore)),
        Some(latest) if latest != destroy.epoch => return Ok(Err(DestroyRefusal::StaleEpoch)),
        Some(_) => {}
    }
    let (provider, env_name, close_requested) = match &destroy.target {
        DestroyTarget::Lane {
            thread_id,
            incarnation,
        } => {
            let binding = match cloud_environments::binding_for_thread(&tx, thread_id)? {
                None => return Ok(Err(DestroyRefusal::NoBinding)),
                Some(CloudBindingRead::Unreadable { .. }) => {
                    return Ok(Err(DestroyRefusal::BindingUnreadable));
                }
                Some(CloudBindingRead::Bound(binding)) => binding,
            };
            let found = match incarnation_row(&tx, thread_id, *incarnation)? {
                None => return Ok(Err(DestroyRefusal::NoIncarnation)),
                Some(IncarnationRead::Readable(found)) if found.provider == binding.provider => {
                    found
                }
                Some(_) => return Ok(Err(DestroyRefusal::IncarnationUnreadable)),
            };
            (found.provider, found.env_name, binding.destroy.is_some())
        }
        DestroyTarget::Orphan { provider, env_name } => {
            if destroy.origin == DestroyOrigin::Idle {
                return Ok(Err(DestroyRefusal::InvalidOrigin));
            }
            if !env_name_is_valid(env_name) {
                return Ok(Err(DestroyRefusal::InvalidName));
            }
            // The predicate of the admission trigger (v139): a row whose thread or creation
            // time has the wrong type does not keep a person from the name.
            if exists(
                &tx,
                "SELECT 1 FROM cloud_incarnations WHERE provider=?1 AND env_name=?2 \
                 AND typeof(thread_id)='text' AND typeof(created_at_ns)='integer'",
                params![provider.as_str(), env_name],
            )? {
                return Ok(Err(DestroyRefusal::NameInLedger));
            }
            (*provider, env_name.clone(), false)
        }
    };
    if destroy.origin == DestroyOrigin::LaneClose && !close_requested {
        return Ok(Err(DestroyRefusal::NotRequested));
    }
    // The host's own destroy of an environment, for either cause, is recorded once.
    if matches!(
        destroy.origin,
        DestroyOrigin::LaneClose | DestroyOrigin::Idle
    ) {
        let existing = tx
            .query_row(
                &format!(
                    "SELECT {DESTROY_COLUMNS} FROM cloud_destroy_ops \
                     WHERE provider=?1 AND env_name=?2 AND origin='lane_close'"
                ),
                params![provider.as_str(), env_name],
                read_destroy,
            )
            .optional()?;
        match existing {
            Some(DestroyRead::Readable(record)) => {
                return Ok(Err(DestroyRefusal::AlreadyRecorded(record)));
            }
            Some(DestroyRead::Unreadable { .. }) => return Ok(Err(DestroyRefusal::Unreadable)),
            None => {}
        }
    }
    let record = DestroyRecord {
        op_id: unused_id(
            &tx,
            "SELECT 1 FROM cloud_destroy_ops WHERE op_id=?1",
            random_u64,
        )?,
        provider,
        env_name,
        target: destroy.target.clone(),
        origin: destroy.origin.clone(),
        epoch: destroy.epoch,
        recorded_at_ns: destroy.at_ns,
    };
    let (form, thread_id, incarnation) = match &record.target {
        DestroyTarget::Lane {
            thread_id,
            incarnation,
        } => ("lane", Some(thread_id.as_str()), Some(*incarnation)),
        DestroyTarget::Orphan { .. } => ("orphan", None, None),
    };
    let (origin, host_cause, surface, client_id) = match &record.origin {
        DestroyOrigin::LaneClose => ("lane_close", None, None, None),
        DestroyOrigin::Idle => ("lane_close", Some("idle"), None, None),
        DestroyOrigin::Human(by) => (
            "human",
            None,
            Some(by.surface.as_str()),
            Some(by.client_id.as_str()),
        ),
    };
    tx.execute(
        &format!(
            "INSERT INTO cloud_destroy_ops({DESTROY_COLUMNS}) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)"
        ),
        params![
            record.op_id,
            form,
            record.provider.as_str(),
            record.env_name,
            thread_id,
            incarnation,
            origin,
            surface,
            client_id,
            record.epoch.0,
            record.recorded_at_ns,
            host_cause,
        ],
    )?;
    tx.commit()?;
    Ok(Ok(record))
}

/// Appends what became of a destroy. Recording the stored answer again writes nothing.
pub(crate) fn record_destroy_outcome(
    conn: &Connection,
    op_id: u64,
    outcome: DestroyOutcomeTag,
    at_ns: i64,
) -> Result<Result<DestroyOutcomeTag, DestroyOutcomeRefusal>, StorageError> {
    // SQLite cannot hold an ID above its integer range, so no destroy has one.
    let Ok(row_id) = i64::try_from(op_id) else {
        return Ok(Err(DestroyOutcomeRefusal::NotFound));
    };
    let tx = immediate(conn)?;
    let destroy = tx
        .query_row(
            &format!("SELECT {DESTROY_COLUMNS} FROM cloud_destroy_ops WHERE op_id=?1"),
            [row_id],
            read_destroy,
        )
        .optional()?;
    match destroy {
        None => return Ok(Err(DestroyOutcomeRefusal::NotFound)),
        Some(DestroyRead::Unreadable { .. }) => {
            return Ok(Err(DestroyOutcomeRefusal::Unreadable));
        }
        Some(DestroyRead::Readable(_)) => {}
    }
    let stored = tx
        .query_row(
            &format!("SELECT {DESTROY_OUTCOME_COLUMNS} FROM cloud_destroy_outcomes WHERE op_id=?1"),
            [row_id],
            read_destroy_outcome,
        )
        .optional()?;
    match stored {
        Some(DestroyOutcomeRead::Readable {
            outcome: stored, ..
        }) => {
            return Ok(if stored == outcome {
                Ok(stored)
            } else {
                Err(DestroyOutcomeRefusal::Conflict(stored))
            });
        }
        Some(DestroyOutcomeRead::Unreadable { .. }) => {
            return Ok(Err(DestroyOutcomeRefusal::Unreadable));
        }
        None => {}
    }
    tx.execute(
        &format!("INSERT INTO cloud_destroy_outcomes({DESTROY_OUTCOME_COLUMNS}) VALUES (?1,?2,?3)"),
        params![row_id, outcome.as_str(), at_ns],
    )?;
    tx.commit()?;
    Ok(Ok(outcome))
}

/// Records that a lane no longer owns the environment of an incarnation. The first record of
/// an incarnation stays.
pub(crate) fn record_env_end(
    conn: &Connection,
    end: &NewEnvEnd,
) -> Result<Result<EnvEnd, EnvEndRefusal>, StorageError> {
    let tx = immediate(conn)?;
    match latest_epoch(&tx)? {
        None => return Ok(Err(EnvEndRefusal::NoRestore)),
        Some(latest) if latest != end.epoch => return Ok(Err(EnvEndRefusal::StaleEpoch)),
        Some(_) => {}
    }
    let found = match incarnation_row(&tx, &end.thread_id, end.incarnation)? {
        None => return Ok(Err(EnvEndRefusal::NoIncarnation)),
        Some(IncarnationRead::Unreadable { .. }) => {
            return Ok(Err(EnvEndRefusal::IncarnationUnreadable));
        }
        Some(IncarnationRead::Readable(found)) => found,
    };
    let Some(recorded) = end_in(&tx, &found, end.cause, end.epoch, end.at_ns)? else {
        return Ok(Err(EnvEndRefusal::Unreadable));
    };
    tx.commit()?;
    Ok(Ok(recorded))
}

/// Records that a wake found no environment: the start had no effect and the lane no longer
/// owns the environment. Both are written in one transaction or neither is.
pub(crate) fn record_wake_absent(
    conn: &Connection,
    key: &StartKey,
    epoch: Epoch,
    at_ns: i64,
) -> Result<Result<EnvEnd, WakeAbsentRefusal>, StorageError> {
    let tx = immediate(conn)?;
    match latest_epoch(&tx)? {
        None => return Ok(Err(WakeAbsentRefusal::NoRestore)),
        Some(latest) if latest != epoch => return Ok(Err(WakeAbsentRefusal::StaleEpoch)),
        Some(_) => {}
    }
    let start = match start_row(&tx, key.op_id)? {
        None => return Ok(Err(WakeAbsentRefusal::NotFound)),
        Some(StartRead::Unreadable { .. }) => return Ok(Err(WakeAbsentRefusal::Unreadable)),
        Some(StartRead::Readable(start))
            if start.thread_id != key.thread_id || start.incarnation != key.incarnation =>
        {
            return Ok(Err(WakeAbsentRefusal::NotFound));
        }
        Some(StartRead::Readable(start)) if start.kind != StartKindTag::Wake => {
            return Ok(Err(WakeAbsentRefusal::NotWake));
        }
        Some(StartRead::Readable(start)) => start,
    };
    let found = match incarnation_row(&tx, &key.thread_id, key.incarnation)? {
        None => return Ok(Err(WakeAbsentRefusal::NoIncarnation)),
        Some(IncarnationRead::Readable(found))
            if found.provider == start.provider && found.env_name == start.env_name =>
        {
            found
        }
        Some(_) => return Ok(Err(WakeAbsentRefusal::IncarnationUnreadable)),
    };
    if let Err(refusal) = record_outcome_in(&tx, key, StartOutcomeTag::NoOp, at_ns)? {
        return Ok(Err(match refusal {
            OutcomeRefusal::NotFound => WakeAbsentRefusal::NotFound,
            OutcomeRefusal::Unreadable => WakeAbsentRefusal::Unreadable,
            OutcomeRefusal::Conflict(stored) => WakeAbsentRefusal::Conflict(stored),
        }));
    }
    let Some(recorded) = end_in(&tx, &found, EndCause::NotFound, epoch, at_ns)? else {
        return Ok(Err(WakeAbsentRefusal::Unreadable));
    };
    tx.commit()?;
    Ok(Ok(recorded))
}

/// The end record of `incarnation`, inserted if there is none. `None` when a record of this
/// incarnation or of its environment cannot be read, or does not name both exactly. The
/// caller holds the write lock.
fn end_in(
    tx: &Connection,
    incarnation: &Incarnation,
    cause: EndCause,
    epoch: Epoch,
    at_ns: i64,
) -> Result<Option<EnvEnd>, StorageError> {
    let stored = rows(
        tx,
        &format!(
            "SELECT {END_COLUMNS} FROM cloud_env_ends \
             WHERE (thread_id=?1 AND incarnation=?2) OR (provider=?3 AND env_name=?4)"
        ),
        params![
            incarnation.thread_id,
            incarnation.incarnation,
            incarnation.provider.as_str(),
            incarnation.env_name,
        ],
        read_end,
    )?;
    let empty = stored.is_empty();
    let earlier = stored.into_iter().find_map(|read| match read {
        EnvEndRead::Readable(end)
            if end.thread_id == incarnation.thread_id
                && end.incarnation == incarnation.incarnation
                && end.provider == incarnation.provider
                && end.env_name == incarnation.env_name =>
        {
            Some(end)
        }
        _ => None,
    });
    if earlier.is_some() || !empty {
        return Ok(earlier);
    }
    let end = EnvEnd {
        provider: incarnation.provider,
        env_name: incarnation.env_name.clone(),
        thread_id: incarnation.thread_id.clone(),
        incarnation: incarnation.incarnation,
        cause,
        epoch,
        at_ns,
    };
    tx.execute(
        &format!("INSERT INTO cloud_env_ends({END_COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7)"),
        params![
            end.provider.as_str(),
            end.env_name,
            end.thread_id,
            end.incarnation,
            end.cause.as_str(),
            end.epoch.0,
            end.at_ns,
        ],
    )?;
    Ok(Some(end))
}

/// The destroy and end records and the names of the ledger, from one read transaction.
pub(crate) fn ownership(conn: &Connection) -> Result<CloudOwnership, StorageError> {
    let tx = conn.unchecked_transaction()?;
    Ok(CloudOwnership {
        destroys: rows(
            &tx,
            &format!(
                "SELECT {DESTROY_COLUMNS} FROM cloud_destroy_ops ORDER BY recorded_at_ns, op_id"
            ),
            [],
            read_destroy,
        )?,
        destroy_outcomes: rows(
            &tx,
            &format!("SELECT {DESTROY_OUTCOME_COLUMNS} FROM cloud_destroy_outcomes ORDER BY op_id"),
            [],
            read_destroy_outcome,
        )?,
        ends: rows(
            &tx,
            &format!("SELECT {END_COLUMNS} FROM cloud_env_ends ORDER BY provider, env_name"),
            [],
            read_end,
        )?,
        names: names(&tx)?,
    })
}

fn names(conn: &Connection) -> Result<LedgerNames, StorageError> {
    let mut names = LedgerNames::default();
    for table in NAMED_TABLES {
        let found = rows(
            conn,
            &format!("SELECT provider, env_name, thread_id FROM {table}"),
            [],
            |row| {
                let named = text(row, 0)?.zip(text(row, 1)?);
                Ok((
                    named.map(|(provider, name)| (provider.to_owned(), name.to_owned())),
                    nameable(row, 2)?,
                ))
            },
        )?;
        for (named, thread_id) in found {
            match named {
                Some(named) => {
                    names.named.insert(named);
                }
                None => names.unnamed.push((table, thread_id)),
            }
        }
    }
    Ok(names)
}

fn is_null(row: &Row<'_>, index: usize) -> rusqlite::Result<bool> {
    Ok(row.get_ref(index)? == ValueRef::Null)
}

pub(super) fn read_destroy(row: &Row<'_>) -> rusqlite::Result<DestroyRead> {
    let op_id = id(row, 0)?;
    let provider = text(row, 2)?.and_then(ProviderTag::parse);
    let env_name = text(row, 3)?.filter(|name| env_name_is_valid(name));
    let target = match text(row, 1)? {
        Some("lane") => match (nameable(row, 4)?, generation(row, 5)?) {
            (Some(thread_id), Some(incarnation)) => Some(DestroyTarget::Lane {
                thread_id,
                incarnation,
            }),
            _ => None,
        },
        Some("orphan") if is_null(row, 4)? && is_null(row, 5)? => {
            provider
                .zip(env_name)
                .map(|(provider, env_name)| DestroyTarget::Orphan {
                    provider,
                    env_name: env_name.to_owned(),
                })
        }
        _ => None,
    };
    // Whether the host destroys because of idleness; `None` for any value no build writes.
    let idle = if is_null(row, 11)? {
        Some(false)
    } else {
        (text(row, 11)? == Some("idle")).then_some(true)
    };
    let origin = match (text(row, 6)?, idle) {
        (Some("lane_close"), Some(idle)) if is_null(row, 7)? && is_null(row, 8)? => Some(if idle {
            DestroyOrigin::Idle
        } else {
            DestroyOrigin::LaneClose
        }),
        (Some("human"), Some(false)) => text(row, 7)?
            .and_then(WaiverSurface::parse)
            .zip(text(row, 8)?.filter(|client| client_id_is_valid(client)))
            .map(|(surface, client_id)| {
                DestroyOrigin::Human(WaiverProvenance {
                    surface,
                    client_id: client_id.to_owned(),
                })
            }),
        _ => None,
    };
    // Only a human destroys an orphan.
    let pair = target.zip(origin).filter(|(target, origin)| {
        matches!(target, DestroyTarget::Lane { .. }) || matches!(origin, DestroyOrigin::Human(_))
    });
    let decoded = (op_id, provider, env_name, pair, id(row, 9)?, int(row, 10)?);
    Ok(match decoded {
        (
            Some(op_id),
            Some(provider),
            Some(env_name),
            Some((target, origin)),
            Some(epoch),
            Some(recorded_at_ns),
        ) => DestroyRead::Readable(DestroyRecord {
            op_id,
            provider,
            env_name: env_name.to_owned(),
            target,
            origin,
            epoch: Epoch(epoch),
            recorded_at_ns,
        }),
        _ => DestroyRead::Unreadable {
            op_id,
            thread_id: nameable(row, 4)?,
            provider,
            env_name: env_name.map(str::to_owned),
        },
    })
}

pub(super) fn read_destroy_outcome(row: &Row<'_>) -> rusqlite::Result<DestroyOutcomeRead> {
    let op_id = id(row, 0)?;
    let decoded = (
        op_id,
        text(row, 1)?.and_then(DestroyOutcomeTag::parse),
        int(row, 2)?,
    );
    Ok(match decoded {
        (Some(op_id), Some(outcome), Some(at_ns)) => DestroyOutcomeRead::Readable {
            op_id,
            outcome,
            at_ns,
        },
        _ => DestroyOutcomeRead::Unreadable { op_id },
    })
}

fn read_end(row: &Row<'_>) -> rusqlite::Result<EnvEndRead> {
    let provider = text(row, 0)?.and_then(ProviderTag::parse);
    let env_name = text(row, 1)?.filter(|name| env_name_is_valid(name));
    let decoded = (
        provider,
        env_name,
        nameable(row, 2)?,
        generation(row, 3)?,
        text(row, 4)?.and_then(EndCause::parse),
        id(row, 5)?,
        int(row, 6)?,
    );
    Ok(match decoded {
        (
            Some(provider),
            Some(env_name),
            Some(thread_id),
            Some(incarnation),
            Some(cause),
            Some(epoch),
            Some(at_ns),
        ) => EnvEndRead::Readable(EnvEnd {
            provider,
            env_name: env_name.to_owned(),
            thread_id,
            incarnation,
            cause,
            epoch: Epoch(epoch),
            at_ns,
        }),
        _ => EnvEndRead::Unreadable {
            thread_id: nameable(row, 2)?,
            provider,
            env_name: env_name.map(str::to_owned),
        },
    })
}
