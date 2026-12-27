//! The cloud environment ledger (ADR 0056 section 2): which lane thread is bound to a cloud
//! environment, and the request to destroy that environment.
//!
//! A thread without a row is local. A row is never replaced or deleted, its binding columns
//! never change, and a destroy request, once written, is never cleared (the triggers of
//! `v124.sql`). Product paths bind nothing yet: every lane is created with `None`.

use event_bus::{LaneValidationError, LaneValidationKind};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::StorageError;
use crate::error::LaneConflictReason;
use crate::lanes::{LaneCreation, lane_id_is_nameable};

#[cfg(all(test, feature = "plan-write-gate"))]
mod plan_gate_tests;
#[cfg(test)]
mod tests;

const PROJECT_KEY_MAX_BYTES: usize = 4096;
const DESTROY_REASON_LANE_CLOSED: &str = "lane_closed";
const COLUMNS: &str = "thread_id, lane_id, provider, project_key, bound_at_ns, \
    destroy_requested_at_ns, destroy_reason, destroy_close_id";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderTag {
    Fly,
    /// Test use only.
    Local,
}

impl ProviderTag {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fly => "fly",
            Self::Local => "local",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "fly" => Some(Self::Fly),
            "local" => Some(Self::Local),
            _ => None,
        }
    }
}

/// The cloud environment a new lane is to run in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewCloudBinding {
    pub provider: ProviderTag,
    /// The caller's identifier of the project, stored as given.
    pub project_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DestroyRequest {
    pub requested_at_ns: i64,
    pub close_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloudBinding {
    pub thread_id: String,
    pub lane_id: String,
    pub provider: ProviderTag,
    pub project_key: String,
    pub bound_at_ns: i64,
    /// Requested by the lane's close; the only reason written so far.
    pub destroy: Option<DestroyRequest>,
}

/// One ledger row. A row this build cannot decode may still stand for a cloud environment, so
/// it is never treated as local, and it does not stop the other rows from being read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudBindingRead {
    Bound(CloudBinding),
    Unreadable {
        /// `None` when the stored ID is not safe to name.
        thread_id: Option<String>,
    },
}

/// Binds the lane [`crate::repo::lanes::create_in`] just returned, in the same transaction.
///
/// A new lane gets a row for `Some` and none for `None`. A retry of an earlier creation writes
/// nothing: it is accepted only when what is stored for the lane's thread matches the request
/// (no row for `None`, a readable row with the same lane, provider and project for `Some`), and
/// is otherwise refused like any other reuse of a creation key.
pub(crate) fn bind_in(
    tx: &Connection,
    creation: &LaneCreation,
    binding: Option<&NewCloudBinding>,
) -> Result<(), StorageError> {
    if let Some(binding) = binding {
        check_project_key(&binding.project_key)?;
    }
    let lane = &creation.lane;
    if creation.created {
        if let Some(binding) = binding {
            tx.execute(
                "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns) \
                 VALUES (?1,?2,?3,?4,?5)",
                params![
                    lane.thread_id,
                    lane.lane_id,
                    binding.provider.as_str(),
                    binding.project_key,
                    lane.created_at_ns,
                ],
            )?;
        }
        return Ok(());
    }
    let same = match (binding, binding_for_thread(tx, &lane.thread_id)?) {
        (None, None) => true,
        (Some(wanted), Some(CloudBindingRead::Bound(stored))) => {
            stored.thread_id == lane.thread_id
                && stored.lane_id == lane.lane_id
                && stored.provider == wanted.provider
                && stored.project_key == wanted.project_key
        }
        _ => false,
    };
    if same {
        Ok(())
    } else {
        Err(StorageError::LaneConflict(
            LaneConflictReason::CreationKeyReused,
        ))
    }
}

/// Records that the environment of a closed lane is to be destroyed, in the transaction of the
/// close. The first request stays; a local lane has no row and nothing is written.
pub(crate) fn request_destroy_on_close(
    tx: &Connection,
    thread_id: &str,
    close_id: &str,
    at_ns: i64,
) -> Result<(), StorageError> {
    tx.execute(
        "UPDATE cloud_environments SET destroy_requested_at_ns=?3, destroy_reason=?4, \
         destroy_close_id=?2 WHERE thread_id=?1 AND destroy_requested_at_ns IS NULL",
        params![thread_id, close_id, at_ns, DESTROY_REASON_LANE_CLOSED],
    )?;
    Ok(())
}

/// What the ledger holds for one thread; `None` means the thread is local.
pub(crate) fn binding_for_thread(
    conn: &Connection,
    thread_id: &str,
) -> Result<Option<CloudBindingRead>, StorageError> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM cloud_environments WHERE thread_id=?1"),
            [thread_id],
            read,
        )
        .optional()?)
}

/// Every row of the ledger, each decoded on its own.
#[cfg_attr(not(test), expect(dead_code, reason = "read by the cloud lifecycle"))]
pub(crate) fn all_bindings(conn: &Connection) -> Result<Vec<CloudBindingRead>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM cloud_environments ORDER BY thread_id"
    ))?;
    let rows = statement
        .query_map([], read)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn check_project_key(value: &str) -> Result<(), StorageError> {
    let kind = if value.trim().is_empty() {
        LaneValidationKind::Empty
    } else if value.len() > PROJECT_KEY_MAX_BYTES {
        LaneValidationKind::TooLarge {
            max: PROJECT_KEY_MAX_BYTES,
            actual: value.len(),
        }
    } else {
        return Ok(());
    };
    Err(StorageError::LaneInvalid(LaneValidationError::new(
        "project_key",
        kind,
    )))
}

/// An error here is an SQL failure; a value that does not decode makes the row unreadable.
fn read(row: &Row<'_>) -> rusqlite::Result<CloudBindingRead> {
    Ok(match decode(row)? {
        Some(binding) => CloudBindingRead::Bound(binding),
        None => CloudBindingRead::Unreadable {
            thread_id: row
                .get_ref(0)?
                .as_str()
                .ok()
                .filter(|id| lane_id_is_nameable(id))
                .map(str::to_owned),
        },
    })
}

fn decode(row: &Row<'_>) -> rusqlite::Result<Option<CloudBinding>> {
    let (Ok(thread_id), Ok(lane_id), Ok(provider), Ok(project_key), Ok(bound_at_ns)) = (
        row.get_ref(0)?.as_str(),
        row.get_ref(1)?.as_str(),
        row.get_ref(2)?.as_str(),
        row.get_ref(3)?.as_str(),
        row.get_ref(4)?.as_i64(),
    ) else {
        return Ok(None);
    };
    let (Ok(requested_at_ns), Ok(reason), Ok(close_id)) = (
        row.get_ref(5)?.as_i64_or_null(),
        row.get_ref(6)?.as_str_or_null(),
        row.get_ref(7)?.as_str_or_null(),
    ) else {
        return Ok(None);
    };
    let destroy = match (requested_at_ns, reason, close_id) {
        (None, None, None) => None,
        (Some(requested_at_ns), Some(DESTROY_REASON_LANE_CLOSED), Some(close_id)) => {
            Some(DestroyRequest {
                requested_at_ns,
                close_id: close_id.to_owned(),
            })
        }
        _ => return Ok(None),
    };
    Ok(ProviderTag::parse(provider).map(|provider| CloudBinding {
        thread_id: thread_id.to_owned(),
        lane_id: lane_id.to_owned(),
        provider,
        project_key: project_key.to_owned(),
        bound_at_ns,
        destroy,
    }))
}
