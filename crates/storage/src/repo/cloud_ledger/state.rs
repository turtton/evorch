//! The state of an incarnation, derived from the ledger in one read transaction.

use std::collections::BTreeSet;

use rusqlite::{Connection, params};

use super::destroy::{
    DESTROY_COLUMNS, DESTROY_OUTCOME_COLUMNS, read_destroy, read_destroy_outcome,
};
use super::{
    INCARNATION_COLUMNS, env_name_is_valid, generation, incarnation_row, nameable,
    read_incarnation, rows, text,
};
use crate::StorageError;
use crate::cloud_ledger::{
    BindingPresence, CloudBindingRead, CloudIncarnationState, DestroyOutcomeRead, DestroyRead,
    DestroyTarget, Incarnation, IncarnationRead, IncarnationStateEntry, ProviderTag,
    ThreadCloudIncarnations,
};
use crate::repo::cloud_environments;

/// What the state of the incarnations of one thread is derived from.
struct Evidence {
    binding: Option<CloudBindingRead>,
    destroys: Vec<DestroyRead>,
    /// The operations with a readable `confirmed` outcome.
    confirmed: BTreeSet<u64>,
}

impl Evidence {
    fn read(conn: &Connection, thread_id: &str) -> Result<Self, StorageError> {
        let confirmed = rows(
            conn,
            &format!(
                "SELECT {DESTROY_OUTCOME_COLUMNS} FROM cloud_destroy_outcomes \
                 WHERE outcome='confirmed'"
            ),
            [],
            read_destroy_outcome,
        )?;
        Ok(Self {
            binding: cloud_environments::binding_for_thread(conn, thread_id)?,
            destroys: rows(
                conn,
                &format!("SELECT {DESTROY_COLUMNS} FROM cloud_destroy_ops"),
                [],
                read_destroy,
            )?,
            confirmed: confirmed
                .into_iter()
                .filter_map(|read| match read {
                    DestroyOutcomeRead::Readable { op_id, .. } => Some(op_id),
                    DestroyOutcomeRead::Unreadable { .. } => None,
                })
                .collect(),
        })
    }

    /// The first rule that applies, from a readable incarnation record.
    fn state_of(&self, incarnation: &Incarnation) -> CloudIncarnationState {
        // Only a destroy of this very incarnation can confirm it: an earlier destroy of an
        // orphan with the same name says nothing about an environment created later.
        let own = || {
            self.destroys.iter().filter_map(|read| match read {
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
        // A destroy that cannot be read may be of any environment it names.
        let may_name_it = self.destroys.iter().any(|read| {
            matches!(
                read,
                DestroyRead::Unreadable { provider: Some(provider), env_name: Some(name), .. }
                    if *provider == incarnation.provider && *name == incarnation.env_name
            )
        });
        if own().next().is_some() || may_name_it {
            return CloudIncarnationState::DestroyRecorded;
        }
        let unidentified = self.destroys.iter().any(|read| match read {
            DestroyRead::Unreadable {
                thread_id,
                provider,
                env_name,
                ..
            } => match (provider, env_name) {
                // Without a name it may be of this thread, or of anyone when unattributed.
                (_, None) => thread_id
                    .as_deref()
                    .is_none_or(|owner| owner == incarnation.thread_id),
                // A name alone does not tell which provider's environment it is.
                (None, Some(_)) => thread_id.as_deref() == Some(&incarnation.thread_id),
                (Some(_), Some(_)) => false,
            },
            DestroyRead::Readable(_) => false,
        });
        match &self.binding {
            _ if unidentified => CloudIncarnationState::Unknown,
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
    Ok(Evidence::read(&tx, thread_id)?.state_of(&found))
}

pub(crate) fn thread_incarnations(
    conn: &Connection,
    thread_id: &str,
) -> Result<ThreadCloudIncarnations, StorageError> {
    let tx = conn.unchecked_transaction()?;
    let evidence = Evidence::read(&tx, thread_id)?;
    let incarnations = rows(
        &tx,
        &format!(
            "SELECT {INCARNATION_COLUMNS} FROM cloud_incarnations \
             WHERE thread_id=?1 ORDER BY incarnation"
        ),
        params![thread_id],
        |row| {
            let provider = text(row, 2)?.and_then(ProviderTag::parse);
            let name = text(row, 3)?.filter(|name| env_name_is_valid(name));
            let state = match read_incarnation(row)? {
                IncarnationRead::Readable(found) => evidence.state_of(&found),
                IncarnationRead::Unreadable { .. } => CloudIncarnationState::Unknown,
            };
            Ok(IncarnationStateEntry {
                incarnation: generation(row, 1)?,
                env: provider.zip(name.map(str::to_owned)),
                state,
            })
        },
    )?;
    let owners = rows(&tx, "SELECT thread_id FROM cloud_incarnations", [], |row| {
        nameable(row, 0)
    })?;
    Ok(ThreadCloudIncarnations {
        binding: match evidence.binding {
            None => BindingPresence::Absent,
            Some(CloudBindingRead::Bound(_)) => BindingPresence::Bound,
            Some(CloudBindingRead::Unreadable { .. }) => BindingPresence::Unreadable,
        },
        incarnations,
        unattributed_rows: owners.iter().any(Option::is_none),
    })
}
