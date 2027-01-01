//! SQL and row decoding of the cloud lane records (`v125.sql`).
//!
//! Each write runs in one `IMMEDIATE` transaction, so the checks it makes (the close fence
//! among them) hold until it commits. The triggers of the migration refuse the same cases.

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::StorageError;
use crate::cloud_ledger::{
    CloudBinding, CloudBindingRead, CloudLedger, CloudRestore, Epoch, Incarnation, IncarnationRead,
    IncarnationRefusal, LedgerCorrupt, NewCloudStart, OutcomeRead, OutcomeRecord, OutcomeRefusal,
    ProviderTag, RestoreMark, RestoreTimeUnreadable, StartKey, StartKindTag, StartOutcomeTag,
    StartRead, StartRecord, StartRefusal, StartState, WaiverProvenance, WaiverRead, WaiverRecord,
    WaiverRefusal, WaiverSurface, WaiverTarget, start_state,
};
use crate::lanes::lane_id_is_nameable;
use crate::repo::cloud_environments;

pub(crate) mod destroy;
pub(crate) mod state;
pub(crate) mod uses;

#[cfg(test)]
mod tests;

const ENV_NAME_MAX_BYTES: usize = 63;
const CLIENT_ID_MAX_CHARS: usize = 256;

const INCARNATION_COLUMNS: &str =
    "thread_id, incarnation, provider, env_name, epoch, created_at_ns";
const START_COLUMNS: &str = "op_id, thread_id, incarnation, kind, provider, env_name, \
    project_key, epoch, recorded_at_ns";
const OUTCOME_COLUMNS: &str = "op_id, outcome, at_ns";
const WAIVER_COLUMNS: &str =
    "waiver_id, op_id, form, thread_id, incarnation, kind, actor, surface, client_id, at_ns";

impl StartKindTag {
    fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Fork => "fork",
            Self::Wake => "wake",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "create" => Some(Self::Create),
            "fork" => Some(Self::Fork),
            "wake" => Some(Self::Wake),
            _ => None,
        }
    }
}

impl StartOutcomeTag {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Effect => "effect",
            Self::NoOp => "noop",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "unknown" => Some(Self::Unknown),
            "effect" => Some(Self::Effect),
            "noop" => Some(Self::NoOp),
            _ => None,
        }
    }
}

impl WaiverSurface {
    fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Web => "web",
            Self::Cli => "cli",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "desktop" => Some(Self::Desktop),
            "web" => Some(Self::Web),
            "cli" => Some(Self::Cli),
            _ => None,
        }
    }
}

fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

/// Opens the next epoch and reads the whole ledger in the same transaction.
pub(crate) fn begin_restore(
    conn: &Connection,
    at_ns: i64,
) -> Result<Result<CloudRestore, LedgerCorrupt>, StorageError> {
    let tx = immediate(conn)?;
    for (table, column) in [("cloud_restores", "epoch"), ("cloud_start_ops", "op_id")] {
        let corrupt = exists(
            &tx,
            &format!("SELECT 1 FROM {table} WHERE typeof({column}) <> 'integer' OR {column} <= 0"),
            [],
        )?;
        if corrupt {
            return Ok(Err(LedgerCorrupt { table }));
        }
    }
    let epoch = latest_epoch(&tx)?
        .map_or(0, |epoch| epoch.0)
        .checked_add(1)
        .ok_or(StorageError::OutOfRange("cloud restore epoch"))?;
    tx.execute(
        "INSERT INTO cloud_restores(epoch,at_ns) VALUES (?1,?2)",
        params![epoch, at_ns],
    )?;
    let ledger = CloudLedger {
        bindings: cloud_environments::all_bindings(&tx)?,
        incarnations: rows(
            &tx,
            &format!(
                "SELECT {INCARNATION_COLUMNS} FROM cloud_incarnations \
                 ORDER BY thread_id, incarnation"
            ),
            [],
            read_incarnation,
        )?,
        starts: rows(
            &tx,
            &format!("SELECT {START_COLUMNS} FROM cloud_start_ops ORDER BY op_id"),
            [],
            read_start,
        )?,
        outcomes: rows(
            &tx,
            &format!("SELECT {OUTCOME_COLUMNS} FROM cloud_start_outcomes ORDER BY op_id, outcome"),
            [],
            read_outcome,
        )?,
        waivers: rows(
            &tx,
            &format!("SELECT {WAIVER_COLUMNS} FROM cloud_waivers ORDER BY at_ns, waiver_id"),
            [],
            read_waiver,
        )?,
        unreadable_restores: rows(
            &tx,
            "SELECT epoch FROM cloud_restores WHERE typeof(at_ns) <> 'integer' ORDER BY epoch",
            [],
            |row| row.get(0).map(Epoch),
        )?,
    };
    tx.commit()?;
    Ok(Ok(CloudRestore {
        mark: RestoreMark {
            epoch: Epoch(epoch),
            at_ns,
        },
        ledger,
    }))
}

/// The first restore after `epoch`. A later one never stands in for it.
pub(crate) fn first_restore_after(
    conn: &Connection,
    epoch: Epoch,
) -> Result<Result<Option<RestoreMark>, RestoreTimeUnreadable>, StorageError> {
    let next = conn
        .query_row(
            "SELECT epoch, at_ns FROM cloud_restores WHERE epoch > ?1 ORDER BY epoch LIMIT 1",
            [epoch.0],
            |row| Ok((row.get::<_, u64>(0)?, row.get_ref(1)?.as_i64().ok())),
        )
        .optional()?;
    Ok(match next {
        None => Ok(None),
        Some((epoch, Some(at_ns))) => Ok(Some(RestoreMark {
            epoch: Epoch(epoch),
            at_ns,
        })),
        Some((epoch, None)) => Err(RestoreTimeUnreadable {
            epoch: Epoch(epoch),
        }),
    })
}

/// Records incarnation 1 of a bound lane. A retry with the same name returns what is stored.
pub(crate) fn record_first_incarnation(
    conn: &Connection,
    thread_id: &str,
    env_name: &str,
    epoch: Epoch,
    at_ns: i64,
) -> Result<Result<Incarnation, IncarnationRefusal>, StorageError> {
    let tx = immediate(conn)?;
    let binding = match open_binding(&tx, thread_id, epoch)? {
        Ok(binding) => binding,
        Err(refusal) => {
            return Ok(Err(match refusal {
                Closed::NoRestore => IncarnationRefusal::NoRestore,
                Closed::StaleEpoch => IncarnationRefusal::StaleEpoch,
                Closed::NoBinding => IncarnationRefusal::NoBinding,
                Closed::BindingUnreadable => IncarnationRefusal::BindingUnreadable,
                Closed::Fenced => IncarnationRefusal::Fenced,
            }));
        }
    };
    if !env_name_is_valid(env_name) {
        return Ok(Err(IncarnationRefusal::InvalidName));
    }
    let existing = tx
        .query_row(
            &format!(
                "SELECT {INCARNATION_COLUMNS} FROM cloud_incarnations \
                 WHERE thread_id=?1 ORDER BY incarnation LIMIT 1"
            ),
            [thread_id],
            read_incarnation,
        )
        .optional()?;
    match existing {
        Some(IncarnationRead::Readable(stored))
            if stored.incarnation == 1
                && stored.env_name == env_name
                && stored.provider == binding.provider =>
        {
            return Ok(Ok(stored));
        }
        Some(IncarnationRead::Readable(stored)) => {
            return Ok(Err(IncarnationRefusal::Conflict(stored)));
        }
        Some(IncarnationRead::Unreadable { .. }) => {
            return Ok(Err(IncarnationRefusal::Unreadable));
        }
        None => {}
    }
    if exists(
        &tx,
        "SELECT 1 FROM cloud_incarnations WHERE provider=?1 AND env_name=?2",
        params![binding.provider.as_str(), env_name],
    )? {
        return Ok(Err(IncarnationRefusal::NameTaken));
    }
    let incarnation = Incarnation {
        thread_id: thread_id.to_owned(),
        incarnation: 1,
        provider: binding.provider,
        env_name: env_name.to_owned(),
        epoch,
        created_at_ns: at_ns,
    };
    tx.execute(
        &format!(
            "INSERT INTO cloud_incarnations({INCARNATION_COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6)"
        ),
        params![
            incarnation.thread_id,
            incarnation.incarnation,
            incarnation.provider.as_str(),
            incarnation.env_name,
            incarnation.epoch.0,
            incarnation.created_at_ns,
        ],
    )?;
    tx.commit()?;
    Ok(Ok(incarnation))
}

/// Records a start in its own transaction; see [`record_start_in`].
pub(crate) fn record_start(
    conn: &Connection,
    start: &NewCloudStart,
) -> Result<Result<StartRecord, StartRefusal>, StorageError> {
    let tx = immediate(conn)?;
    let recorded = record_start_in(&tx, start)?;
    if recorded.is_ok() {
        tx.commit()?;
    }
    Ok(recorded)
}

/// The checks and the insert of one start. The caller holds the write lock of `tx`.
fn record_start_in(
    tx: &Connection,
    start: &NewCloudStart,
) -> Result<Result<StartRecord, StartRefusal>, StorageError> {
    let binding = match open_binding(tx, &start.thread_id, start.epoch)? {
        Ok(binding) => binding,
        Err(refusal) => {
            return Ok(Err(match refusal {
                Closed::NoRestore => StartRefusal::NoRestore,
                Closed::StaleEpoch => StartRefusal::StaleEpoch,
                Closed::NoBinding => StartRefusal::NoBinding,
                Closed::BindingUnreadable => StartRefusal::BindingUnreadable,
                Closed::Fenced => StartRefusal::Fenced,
            }));
        }
    };
    let incarnation = match incarnation_row(tx, &start.thread_id, start.incarnation)? {
        None => return Ok(Err(StartRefusal::NoIncarnation)),
        Some(IncarnationRead::Readable(found)) if found.provider == binding.provider => found,
        Some(_) => return Ok(Err(StartRefusal::IncarnationUnreadable)),
    };
    if exists(
        tx,
        "SELECT 1 FROM cloud_incarnations WHERE thread_id=?1 AND incarnation > ?2",
        params![start.thread_id, start.incarnation],
    )? {
        return Ok(Err(StartRefusal::NotCurrentIncarnation));
    }
    let record = StartRecord {
        op_id: unused_id(
            tx,
            "SELECT 1 FROM cloud_start_ops WHERE op_id=?1",
            random_u64,
        )?,
        thread_id: incarnation.thread_id,
        incarnation: incarnation.incarnation,
        kind: start.kind,
        provider: incarnation.provider,
        env_name: incarnation.env_name,
        project_key: binding.project_key,
        epoch: start.epoch,
        recorded_at_ns: start.at_ns,
    };
    tx.execute(
        &format!(
            "INSERT INTO cloud_start_ops({START_COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)"
        ),
        params![
            record.op_id,
            record.thread_id,
            record.incarnation,
            record.kind.as_str(),
            record.provider.as_str(),
            record.env_name,
            record.project_key,
            record.epoch.0,
            record.recorded_at_ns,
        ],
    )?;
    Ok(Ok(record))
}

/// Appends what became of a start. Recording the stored answer again writes nothing.
pub(crate) fn record_outcome(
    conn: &Connection,
    key: &StartKey,
    outcome: StartOutcomeTag,
    at_ns: i64,
) -> Result<Result<StartState, OutcomeRefusal>, StorageError> {
    let tx = immediate(conn)?;
    let recorded = record_outcome_in(&tx, key, outcome, at_ns)?;
    if recorded.is_ok() {
        tx.commit()?;
    }
    Ok(recorded)
}

/// The checks and the insert of one outcome. The caller holds the write lock of `tx`.
fn record_outcome_in(
    tx: &Connection,
    key: &StartKey,
    outcome: StartOutcomeTag,
    at_ns: i64,
) -> Result<Result<StartState, OutcomeRefusal>, StorageError> {
    match start_row(tx, key.op_id)? {
        None => return Ok(Err(OutcomeRefusal::NotFound)),
        Some(StartRead::Unreadable { .. }) => return Ok(Err(OutcomeRefusal::Unreadable)),
        Some(StartRead::Readable(start)) => {
            if start.thread_id != key.thread_id || start.incarnation != key.incarnation {
                return Ok(Err(OutcomeRefusal::NotFound));
            }
        }
    }
    let stored = outcomes_of(tx, key.op_id)?;
    let readable = |wanted: fn(StartOutcomeTag) -> bool| {
        stored.iter().find_map(|read| match read {
            OutcomeRead::Readable(record) if wanted(record.outcome) => Some(record.outcome),
            _ => None,
        })
    };
    if let Some(resolved) = readable(|outcome| outcome != StartOutcomeTag::Unknown) {
        return Ok(if resolved == outcome {
            Ok(StartState::Resolved(resolved))
        } else {
            Err(OutcomeRefusal::Conflict(resolved))
        });
    }
    if outcome == StartOutcomeTag::Unknown
        && readable(|outcome| outcome == StartOutcomeTag::Unknown).is_some()
    {
        return Ok(Ok(StartState::Unknown));
    }
    // Whatever blocks the insert now is a row this build cannot read.
    if exists(
        tx,
        "SELECT 1 FROM cloud_start_outcomes \
         WHERE op_id=?1 AND (outcome=?2 OR outcome IN ('effect','noop'))",
        params![key.op_id, outcome.as_str()],
    )? {
        return Ok(Err(OutcomeRefusal::Unreadable));
    }
    tx.execute(
        "INSERT INTO cloud_start_outcomes(op_id,outcome,at_ns) VALUES (?1,?2,?3)",
        params![key.op_id, outcome.as_str(), at_ns],
    )?;
    Ok(Ok(match outcome {
        StartOutcomeTag::Unknown => StartState::Unknown,
        resolved => StartState::Resolved(resolved),
    }))
}

/// Records a human's waiver of a start whose state is unknown, named in full.
pub(crate) fn record_waiver(
    conn: &Connection,
    target: &WaiverTarget,
    by: &WaiverProvenance,
    at_ns: i64,
) -> Result<Result<WaiverRecord, WaiverRefusal>, StorageError> {
    // A record that would not decode again must not be written.
    if !client_id_is_valid(&by.client_id) {
        return Err(StorageError::OutOfRange("cloud waiver client_id"));
    }
    let tx = immediate(conn)?;
    let op_id = target.op_id();
    let start_epoch = match (start_row(&tx, op_id)?, target) {
        (
            Some(StartRead::Readable(start)),
            WaiverTarget::Start {
                thread_id,
                incarnation,
                kind,
                ..
            },
        ) if start.thread_id == *thread_id
            && start.incarnation == *incarnation
            && start.kind == *kind =>
        {
            Some(start.epoch)
        }
        (Some(StartRead::Unreadable { .. }), WaiverTarget::Row { .. }) => None,
        _ => return Ok(Err(WaiverRefusal::NotFound)),
    };
    let current = latest_epoch(&tx)?.ok_or(StorageError::OutOfRange("cloud restore epoch"))?;
    match start_state(op_id, start_epoch, &outcomes_of(&tx, op_id)?, current) {
        StartState::Resolved(_) => return Ok(Err(WaiverRefusal::NotFound)),
        StartState::InFlight => return Ok(Err(WaiverRefusal::NotWaivable)),
        StartState::Unknown => {}
    }
    let waivers = rows(
        &tx,
        &format!(
            "SELECT {WAIVER_COLUMNS} FROM cloud_waivers WHERE op_id=?1 ORDER BY at_ns, waiver_id"
        ),
        [op_id],
        read_waiver,
    )?;
    let earlier = waivers.into_iter().find_map(|read| match read {
        WaiverRead::Readable(record) if record.target == *target => Some(record),
        _ => None,
    });
    if let Some(record) = earlier {
        return Ok(Err(WaiverRefusal::AlreadyWaived(record)));
    }
    let record = WaiverRecord {
        waiver_id: unused_id(
            &tx,
            "SELECT 1 FROM cloud_waivers WHERE waiver_id=?1",
            random_u64,
        )?,
        target: target.clone(),
        by: by.clone(),
        at_ns,
    };
    let (form, thread_id, incarnation, kind) = match target {
        WaiverTarget::Start {
            thread_id,
            incarnation,
            kind,
            ..
        } => (
            "start",
            Some(thread_id.as_str()),
            Some(*incarnation),
            Some(kind.as_str()),
        ),
        WaiverTarget::Row { .. } => ("row", None, None, None),
    };
    tx.execute(
        &format!(
            "INSERT INTO cloud_waivers({WAIVER_COLUMNS}) \
             VALUES (?1,?2,?3,?4,?5,?6,'human',?7,?8,?9)"
        ),
        params![
            record.waiver_id,
            op_id,
            form,
            thread_id,
            incarnation,
            kind,
            record.by.surface.as_str(),
            record.by.client_id,
            record.at_ns,
        ],
    )?;
    tx.commit()?;
    Ok(Ok(record))
}

/// Writes a binding row directly. No product path binds a lane yet.
#[cfg(feature = "test-support")]
pub(crate) fn bind_for_test(
    conn: &Connection,
    thread_id: &str,
    lane_id: &str,
    provider: ProviderTag,
    project_key: &str,
    at_ns: i64,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns) \
         VALUES (?1,?2,?3,?4,?5)",
        params![thread_id, lane_id, provider.as_str(), project_key, at_ns],
    )?;
    Ok(())
}

enum Closed {
    NoRestore,
    StaleEpoch,
    NoBinding,
    BindingUnreadable,
    Fenced,
}

/// The binding a new record may be made for: `epoch` is the latest one, the binding can be
/// read and its destroy has not been requested.
fn open_binding(
    conn: &Connection,
    thread_id: &str,
    epoch: Epoch,
) -> Result<Result<CloudBinding, Closed>, StorageError> {
    match latest_epoch(conn)? {
        None => return Ok(Err(Closed::NoRestore)),
        Some(latest) if latest != epoch => return Ok(Err(Closed::StaleEpoch)),
        Some(_) => {}
    }
    Ok(
        match cloud_environments::binding_for_thread(conn, thread_id)? {
            None => Err(Closed::NoBinding),
            Some(CloudBindingRead::Unreadable { .. }) => Err(Closed::BindingUnreadable),
            Some(CloudBindingRead::Bound(binding)) if binding.destroy.is_some() => {
                Err(Closed::Fenced)
            }
            Some(CloudBindingRead::Bound(binding)) => Ok(binding),
        },
    )
}

fn latest_epoch(conn: &Connection) -> Result<Option<Epoch>, StorageError> {
    let latest: Option<u64> =
        conn.query_row("SELECT MAX(epoch) FROM cloud_restores", [], |row| {
            row.get(0)
        })?;
    Ok(latest.map(Epoch))
}

fn exists(
    conn: &Connection,
    query: &str,
    params: impl rusqlite::Params,
) -> Result<bool, StorageError> {
    Ok(conn.query_row(&format!("SELECT EXISTS({query})"), params, |row| row.get(0))?)
}

fn rows<T>(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, StorageError> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement
        .query_map(params, read)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn incarnation_row(
    conn: &Connection,
    thread_id: &str,
    incarnation: u32,
) -> Result<Option<IncarnationRead>, StorageError> {
    Ok(conn
        .query_row(
            &incarnation_row_sql(),
            params![thread_id, incarnation],
            read_incarnation,
        )
        .optional()?)
}

fn incarnation_row_sql() -> String {
    format!(
        "SELECT {INCARNATION_COLUMNS} FROM cloud_incarnations \
         WHERE thread_id=?1 AND incarnation=?2"
    )
}

/// `None` when no start has this ID, which includes IDs SQLite cannot hold.
fn start_row(conn: &Connection, op_id: u64) -> Result<Option<StartRead>, StorageError> {
    let Ok(op_id) = i64::try_from(op_id) else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            &format!("SELECT {START_COLUMNS} FROM cloud_start_ops WHERE op_id=?1"),
            [op_id],
            read_start,
        )
        .optional()?)
}

fn outcomes_of(conn: &Connection, op_id: u64) -> Result<Vec<OutcomeRead>, StorageError> {
    rows(
        conn,
        &format!(
            "SELECT {OUTCOME_COLUMNS} FROM cloud_start_outcomes WHERE op_id=?1 ORDER BY outcome"
        ),
        [op_id],
        read_outcome,
    )
}

/// A positive 63-bit ID not taken by a row. It is drawn at random, not counted in the
/// database, so that an ID whose commit was lost is not handed out again.
fn unused_id(
    conn: &Connection,
    taken: &str,
    mut draw: impl FnMut() -> Result<u64, StorageError>,
) -> Result<u64, StorageError> {
    loop {
        let id = draw()? >> 1;
        if id != 0 && !exists(conn, taken, [id])? {
            return Ok(id);
        }
    }
}

fn random_u64() -> Result<u64, StorageError> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes)
        .map_err(|_| StorageError::Io("random source unavailable".into()))?;
    Ok(u64::from_le_bytes(bytes))
}

fn env_name_is_valid(name: &str) -> bool {
    name.len() <= ENV_NAME_MAX_BYTES
        && name.starts_with(|first: char| first.is_ascii_lowercase())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn client_id_is_valid(client_id: &str) -> bool {
    !client_id.is_empty() && client_id.chars().count() <= CLIENT_ID_MAX_CHARS
}

// An error from a reader below is an SQL failure; a value that does not decode makes only
// its row unreadable.

fn text<'a>(row: &'a Row<'_>, index: usize) -> rusqlite::Result<Option<&'a str>> {
    Ok(row.get_ref(index)?.as_str().ok())
}

fn int(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<i64>> {
    Ok(row.get_ref(index)?.as_i64().ok())
}

/// An ID or an epoch: a positive integer.
fn id(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    Ok(int(row, index)?
        .and_then(|value| u64::try_from(value).ok())
        .filter(|value| *value > 0))
}

fn generation(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u32>> {
    Ok(id(row, index)?.and_then(|value| u32::try_from(value).ok()))
}

fn nameable(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    Ok(text(row, index)?
        .filter(|id| lane_id_is_nameable(id))
        .map(str::to_owned))
}

fn read_incarnation(row: &Row<'_>) -> rusqlite::Result<IncarnationRead> {
    let decoded = (
        text(row, 0)?,
        generation(row, 1)?,
        text(row, 2)?.and_then(ProviderTag::parse),
        text(row, 3)?.filter(|name| env_name_is_valid(name)),
        id(row, 4)?,
        int(row, 5)?,
    );
    Ok(match decoded {
        (
            Some(thread_id),
            Some(incarnation),
            Some(provider),
            Some(env_name),
            Some(epoch),
            Some(created_at_ns),
        ) => IncarnationRead::Readable(Incarnation {
            thread_id: thread_id.to_owned(),
            incarnation,
            provider,
            env_name: env_name.to_owned(),
            epoch: Epoch(epoch),
            created_at_ns,
        }),
        _ => IncarnationRead::Unreadable {
            thread_id: nameable(row, 0)?,
        },
    })
}

fn read_start(row: &Row<'_>) -> rusqlite::Result<StartRead> {
    // Restore refuses an `op_id` outside this range before any start is read.
    let op_id: u64 = row.get(0)?;
    let provider = text(row, 4)?.and_then(ProviderTag::parse);
    let env_name = text(row, 5)?.filter(|name| env_name_is_valid(name));
    let project_key = text(row, 6)?;
    let decoded = (
        text(row, 1)?,
        generation(row, 2)?,
        text(row, 3)?.and_then(StartKindTag::parse),
        provider,
        env_name,
        project_key,
        id(row, 7)?,
        int(row, 8)?,
    );
    Ok(match decoded {
        (
            Some(thread_id),
            Some(incarnation),
            Some(kind),
            Some(provider),
            Some(env_name),
            Some(project_key),
            Some(epoch),
            Some(recorded_at_ns),
        ) => StartRead::Readable(StartRecord {
            op_id,
            thread_id: thread_id.to_owned(),
            incarnation,
            kind,
            provider,
            env_name: env_name.to_owned(),
            project_key: project_key.to_owned(),
            epoch: Epoch(epoch),
            recorded_at_ns,
        }),
        _ => StartRead::Unreadable {
            op_id,
            thread_id: nameable(row, 1)?,
            env: provider.zip(env_name.map(str::to_owned)),
            project_key: project_key.map(str::to_owned),
        },
    })
}

fn read_outcome(row: &Row<'_>) -> rusqlite::Result<OutcomeRead> {
    let op_id = id(row, 0)?;
    let decoded = (
        op_id,
        text(row, 1)?.and_then(StartOutcomeTag::parse),
        int(row, 2)?,
    );
    Ok(match decoded {
        (Some(op_id), Some(outcome), Some(at_ns)) => OutcomeRead::Readable(OutcomeRecord {
            op_id,
            outcome,
            at_ns,
        }),
        _ => OutcomeRead::Unreadable { op_id },
    })
}

fn read_waiver(row: &Row<'_>) -> rusqlite::Result<WaiverRead> {
    let waiver_id = id(row, 0)?;
    let op_id = id(row, 1)?;
    let target = match (op_id, text(row, 2)?) {
        (Some(op_id), Some("start")) => {
            let kind = text(row, 5)?.and_then(StartKindTag::parse);
            match (text(row, 3)?, generation(row, 4)?, kind) {
                (Some(thread_id), Some(incarnation), Some(kind)) => Some(WaiverTarget::Start {
                    thread_id: thread_id.to_owned(),
                    incarnation,
                    op_id,
                    kind,
                }),
                _ => None,
            }
        }
        (Some(op_id), Some("row")) => {
            let bare = (3..=5).try_fold(true, |bare, index| {
                Ok::<_, rusqlite::Error>(bare && row.get_ref(index)? == ValueRef::Null)
            })?;
            bare.then_some(WaiverTarget::Row { op_id })
        }
        _ => None,
    };
    let by = match (
        text(row, 6)?,
        text(row, 7)?.and_then(WaiverSurface::parse),
        text(row, 8)?.filter(|client| client_id_is_valid(client)),
    ) {
        (Some("human"), Some(surface), Some(client_id)) => Some(WaiverProvenance {
            surface,
            client_id: client_id.to_owned(),
        }),
        _ => None,
    };
    Ok(match (waiver_id, target, by, int(row, 9)?) {
        (Some(waiver_id), Some(target), Some(by), Some(at_ns)) => {
            WaiverRead::Readable(WaiverRecord {
                waiver_id,
                target,
                by,
                at_ns,
            })
        }
        _ => WaiverRead::Unreadable { waiver_id, op_id },
    })
}
