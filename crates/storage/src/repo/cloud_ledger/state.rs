//! The state of an incarnation, derived from the ledger in one read transaction.
//!
//! The reads are per thread and indexed: a destroy that is neither of the thread nor names
//! one of its environments is not fetched. A destroy belongs to a thread by the text of its
//! thread ID, as an incarnation does; whether an ID may be shown plays no part.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};

use super::destroy::{
    DESTROY_COLUMNS, DESTROY_OUTCOME_COLUMNS, read_destroy, read_destroy_outcome,
};
use super::{
    INCARNATION_COLUMNS, env_name_is_valid, generation, incarnation_row, read_incarnation, rows,
    text,
};
use crate::StorageError;
use crate::cloud_ledger::{
    BindingPresence, CloudBindingRead, CloudIncarnationState, DestroyOutcomeRead,
    DestroyOutcomeTag, DestroyRead, DestroyTarget, Incarnation, IncarnationRead,
    IncarnationStateEntry, ProviderTag, ThreadCloudIncarnations,
};
use crate::repo::cloud_environments;

#[cfg(test)]
pub(crate) mod scanning_all;

/// A destroy that names neither a readable environment nor a thread. The text is the WHERE of
/// the index `cloud_destroy_ops_unattributed`, which serves the query only while they agree.
///
/// A thread ID fails closed only when it is not text (NULL or a blob). A text one, invalid
/// UTF-8 included, belongs to the thread whose ID it equals byte for byte. Known limitation: a
/// corrupted copy of a thread's own ID that is still text is not detected. Such a row is
/// neither that thread's nor unattributed, though a destroy still counts for an environment it
/// readably names.
pub(super) const UNATTRIBUTED_NAMELESS: &str = "(typeof(env_name) <> 'text' \
    OR length(CAST(env_name AS BLOB)) NOT BETWEEN 1 AND 63 \
    OR length(CAST(env_name AS BLOB)) <> length(env_name) \
    OR env_name NOT GLOB '[a-z]*' OR env_name GLOB '*[^a-z0-9-]*') \
   AND typeof(thread_id) <> 'text'";

/// Whether an incarnation row has a thread ID that is not text. The column has TEXT affinity
/// and is NOT NULL, so such a value is a blob, which sorts after every text.
pub(super) const UNATTRIBUTED_INCARNATIONS: &str =
    "SELECT EXISTS(SELECT 1 FROM cloud_incarnations WHERE thread_id >= x'')";

/// The incarnations of one thread.
pub(super) fn listing_sql() -> String {
    format!(
        "SELECT {INCARNATION_COLUMNS} FROM cloud_incarnations \
         WHERE thread_id=?1 ORDER BY incarnation"
    )
}

// A destroy read must not fall back to a scan of every destroy, which the planner may choose
// once the statistics of `ANALYZE` make an index look useless: with `INDEXED BY`, a missing
// or unusable index is an error instead.

/// The destroys that name one environment.
pub(super) fn naming_sql() -> String {
    format!(
        "SELECT {DESTROY_COLUMNS} FROM cloud_destroy_ops \
         INDEXED BY cloud_destroy_ops_env WHERE provider=?1 AND env_name=?2"
    )
}

/// The destroys of one thread.
pub(super) fn thread_destroys_sql() -> String {
    format!(
        "SELECT {DESTROY_COLUMNS} FROM cloud_destroy_ops \
         INDEXED BY cloud_destroy_ops_thread WHERE thread_id=?1"
    )
}

/// Whether any destroy is [`UNATTRIBUTED_NAMELESS`].
pub(super) fn unattributed_destroys_sql() -> String {
    format!(
        "SELECT EXISTS(SELECT 1 FROM cloud_destroy_ops \
         INDEXED BY cloud_destroy_ops_unattributed WHERE {UNATTRIBUTED_NAMELESS})"
    )
}

/// The outcome of one destroy.
pub(super) fn outcome_sql() -> String {
    format!("SELECT {DESTROY_OUTCOME_COLUMNS} FROM cloud_destroy_outcomes WHERE op_id=?1")
}

/// What one derivation read.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct EvidenceCost {
    pub(super) statements: u32,
    pub(super) rows: u32,
}

/// What the state of the incarnations of one thread is derived from.
struct Evidence {
    binding: Option<CloudBindingRead>,
    /// The destroys that name the environment of a readable incarnation, by environment.
    naming: BTreeMap<(&'static str, String), Vec<DestroyRead>>,
    /// A destroy of this thread has a provider or a name that cannot be read.
    thread_unidentified: bool,
    /// A destroy names neither a readable environment nor a thread.
    unattributed_nameless: bool,
    /// The lane destroys among `naming` whose outcome reads `confirmed`.
    confirmed: BTreeSet<u64>,
    #[cfg(test)]
    cost: EvidenceCost,
}

impl Evidence {
    /// `environments` are those of the readable incarnations asked about.
    fn read(
        conn: &Connection,
        thread_id: &str,
        environments: &[(ProviderTag, &str)],
    ) -> Result<Self, StorageError> {
        let mut evidence = Self {
            binding: cloud_environments::binding_for_thread(conn, thread_id)?,
            naming: BTreeMap::new(),
            thread_unidentified: false,
            unattributed_nameless: false,
            confirmed: BTreeSet::new(),
            #[cfg(test)]
            cost: EvidenceCost::default(),
        };
        evidence.count(usize::from(evidence.binding.is_some()));

        let naming = naming_sql();
        for (provider, env_name) in environments {
            let provider = provider.as_str();
            let found = rows(conn, &naming, params![provider, env_name], read_destroy)?;
            evidence.count(found.len());
            evidence
                .naming
                .insert((provider, (*env_name).to_owned()), found);
        }

        // These two run even with no environment to ask about, so that a broken table is an
        // error for every thread.
        let of_thread = rows(
            conn,
            &thread_destroys_sql(),
            params![thread_id],
            read_destroy,
        )?;
        evidence.count(of_thread.len());
        // A row without a provider or a name is never readable.
        evidence.thread_unidentified = of_thread.iter().any(|read| {
            matches!(
                read,
                DestroyRead::Unreadable { provider, env_name, .. }
                    if provider.is_none() || env_name.is_none()
            )
        });
        evidence.unattributed_nameless =
            conn.query_row(&unattributed_destroys_sql(), [], |row| row.get(0))?;
        evidence.count(1);

        let lane_destroys: Vec<u64> = evidence
            .naming
            .values()
            .flatten()
            .filter_map(|read| match read {
                DestroyRead::Readable(record)
                    if matches!(record.target, DestroyTarget::Lane { .. }) =>
                {
                    Some(record.op_id)
                }
                _ => None,
            })
            .collect();
        let outcome = outcome_sql();
        // Prepared even with no destroy to ask about, so that a missing table is an error.
        conn.prepare(&outcome)?;
        for op_id in lane_destroys {
            // A readable ID came out of SQLite's integer range.
            let row_id = i64::try_from(op_id)
                .map_err(|_| StorageError::OutOfRange("cloud destroy op_id"))?;
            let found = rows(conn, &outcome, [row_id], read_destroy_outcome)?;
            evidence.count(found.len());
            if found.iter().any(|read| {
                matches!(
                    read,
                    DestroyOutcomeRead::Readable {
                        outcome: DestroyOutcomeTag::Confirmed,
                        ..
                    }
                )
            }) {
                evidence.confirmed.insert(op_id);
            }
        }
        Ok(evidence)
    }

    /// Notes one statement and the rows it returned, which only the tests look at.
    fn count(&mut self, _rows: usize) {
        #[cfg(test)]
        {
            self.cost.statements += 1;
            self.cost.rows += u32::try_from(_rows).unwrap_or(u32::MAX);
        }
    }

    /// The first rule that applies, from a readable incarnation record.
    fn state_of(&self, incarnation: &Incarnation) -> CloudIncarnationState {
        let group = self
            .naming
            .get(&(incarnation.provider.as_str(), incarnation.env_name.clone()))
            .map_or(&[][..], Vec::as_slice);
        // Only a destroy of this very incarnation can confirm it: an earlier destroy of an
        // orphan with the same name says nothing about an environment created later.
        let own = || {
            group.iter().filter_map(|read| match read {
                DestroyRead::Readable(record)
                    if matches!(
                        &record.target,
                        DestroyTarget::Lane { thread_id, incarnation: number }
                            if *thread_id == incarnation.thread_id
                                && *number == incarnation.incarnation
                    ) && record.provider == incarnation.provider
                        && record.env_name == incarnation.env_name =>
                {
                    Some(record.op_id)
                }
                _ => None,
            })
        };
        if own().any(|op_id| self.confirmed.contains(&op_id)) {
            return CloudIncarnationState::DestroyConfirmed;
        }
        // A destroy that cannot be read may be of any environment it names, whatever thread it
        // says it is of.
        let may_name_it = group.iter().any(|read| {
            matches!(
                read,
                DestroyRead::Unreadable { provider: Some(provider), env_name: Some(name), .. }
                    if *provider == incarnation.provider && *name == incarnation.env_name
            )
        });
        if own().next().is_some() || may_name_it {
            return CloudIncarnationState::DestroyRecorded;
        }
        match &self.binding {
            // Without a name a destroy may be of this thread, or of anyone when unattributed;
            // a name alone does not tell which provider's environment it is.
            _ if self.thread_unidentified || self.unattributed_nameless => {
                CloudIncarnationState::Unknown
            }
            None | Some(CloudBindingRead::Unreadable { .. }) => CloudIncarnationState::Unknown,
            Some(CloudBindingRead::Bound(binding)) if binding.destroy.is_some() => {
                CloudIncarnationState::Closing
            }
            Some(CloudBindingRead::Bound(_)) => CloudIncarnationState::Live,
        }
    }
}

pub(crate) fn incarnation_state(
    conn: &Connection,
    thread_id: &str,
    incarnation: u32,
) -> Result<CloudIncarnationState, StorageError> {
    let tx = conn.unchecked_transaction()?;
    let Some(IncarnationRead::Readable(found)) = incarnation_row(&tx, thread_id, incarnation)?
    else {
        return Ok(CloudIncarnationState::Unknown);
    };
    let environment = (found.provider, found.env_name.as_str());
    Ok(Evidence::read(&tx, thread_id, &[environment])?.state_of(&found))
}

/// A row of the listing before its state is derived.
struct Listed {
    incarnation: Option<u32>,
    env: Option<(ProviderTag, String)>,
    read: IncarnationRead,
}

pub(crate) fn thread_incarnations(
    conn: &Connection,
    thread_id: &str,
) -> Result<ThreadCloudIncarnations, StorageError> {
    Ok(derive_thread(conn, thread_id)?.0)
}

#[cfg(test)]
pub(super) fn thread_incarnations_with_cost(
    conn: &Connection,
    thread_id: &str,
) -> Result<(ThreadCloudIncarnations, EvidenceCost), StorageError> {
    let (listing, evidence) = derive_thread(conn, thread_id)?;
    Ok((listing, evidence.cost))
}

fn derive_thread(
    conn: &Connection,
    thread_id: &str,
) -> Result<(ThreadCloudIncarnations, Evidence), StorageError> {
    let tx = conn.unchecked_transaction()?;
    let listed = rows(&tx, &listing_sql(), params![thread_id], |row| {
        let provider = text(row, 2)?.and_then(ProviderTag::parse);
        let name = text(row, 3)?.filter(|name| env_name_is_valid(name));
        Ok(Listed {
            env: provider.zip(name.map(str::to_owned)),
            read: read_incarnation(row)?,
            incarnation: generation(row, 1)?,
        })
    })?;
    let environments: Vec<_> = listed
        .iter()
        .filter_map(|listed| match &listed.read {
            IncarnationRead::Readable(found) => Some((found.provider, found.env_name.as_str())),
            IncarnationRead::Unreadable { .. } => None,
        })
        .collect();
    let mut evidence = Evidence::read(&tx, thread_id, &environments)?;
    evidence.count(listed.len());
    let unattributed_rows = tx.query_row(UNATTRIBUTED_INCARNATIONS, [], |row| row.get(0))?;
    evidence.count(1);
    let incarnations = listed
        .into_iter()
        .map(|listed| IncarnationStateEntry {
            state: match &listed.read {
                IncarnationRead::Readable(found) => evidence.state_of(found),
                IncarnationRead::Unreadable { .. } => CloudIncarnationState::Unknown,
            },
            incarnation: listed.incarnation,
            env: listed.env,
        })
        .collect();
    let listing = ThreadCloudIncarnations {
        binding: match &evidence.binding {
            None => BindingPresence::Absent,
            Some(CloudBindingRead::Bound(_)) => BindingPresence::Bound,
            Some(CloudBindingRead::Unreadable { .. }) => BindingPresence::Unreadable,
        },
        incarnations,
        unattributed_rows,
    };
    Ok((listing, evidence))
}
