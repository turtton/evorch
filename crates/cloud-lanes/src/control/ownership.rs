//! Which environments the lanes own, by the rows of the ledger.
//!
//! The state of an incarnation is that of the first rule that applies to it, in the order of
//! the variants of [`Ownership`]. [`Ownership::with`] keeps that order when evidence arrives
//! later, so a late answer never undoes an end, a quarantine, a close or a later generation.
//!
//! Only a create or fork that took effect makes a lane own an environment: not the
//! incarnation record, not the environment being listed, not a waiver.

use std::collections::{BTreeMap, BTreeSet};

use config::CloudProviderKind;
use storage::cloud_ledger::{
    CloudBindingRead, CloudLedger, CloudOwnership, DestroyOutcomeRead, DestroyRead, DestroyTarget,
    EndCause, EnvEndRead, IncarnationRead, OutcomeRead, ProviderTag, StartKindTag, StartOutcomeTag,
    StartRead,
};

use super::{AutoDestroyScope, Condition};
use crate::cap::{EnvKey, ProjectKey, ThreadKey};
use crate::ledger::env_key;

/// Why a lane no longer owns an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedBy {
    DestroyRecorded,
    EndRecorded(EndCause),
    /// A destroy or end row that names the environment cannot be read.
    UnreadableRecord,
}

/// What a lane has to do with the environment of one incarnation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    /// The environment is of a provider this owner does not control.
    OtherProvider,
    Ended(EndedBy),
    /// A row that may be about it cannot be read: nothing is sent.
    Quarantined,
    /// The close of the lane requested the destroy.
    Closed,
    /// The lane has a later incarnation.
    Superseded,
    /// A create or fork of this incarnation took effect.
    Owned,
    /// A create or fork may have taken effect.
    Unproven,
    /// No create or fork of it took effect; only a new create may be sent.
    Unestablished,
}

impl Ownership {
    const fn rule(self) -> u8 {
        match self {
            Self::OtherProvider => 0,
            Self::Ended(EndedBy::DestroyRecorded) => 1,
            Self::Ended(EndedBy::EndRecorded(_)) => 2,
            Self::Ended(EndedBy::UnreadableRecord) => 3,
            Self::Quarantined => 4,
            Self::Closed => 5,
            Self::Superseded => 6,
            Self::Owned => 7,
            Self::Unproven => 8,
            Self::Unestablished => 9,
        }
    }

    /// The state once `evidence` is added: whichever of the two has the earlier rule.
    #[must_use]
    pub const fn with(self, evidence: Self) -> Self {
        if evidence.rule() < self.rule() {
            evidence
        } else {
            self
        }
    }

    /// What one create or fork shows by its recorded outcome, `None` when it has none.
    #[must_use]
    pub const fn of_create(outcome: Option<StartOutcomeTag>) -> Self {
        match outcome {
            Some(StartOutcomeTag::Effect) => Self::Owned,
            Some(StartOutcomeTag::NoOp) => Self::Unestablished,
            Some(StartOutcomeTag::Unknown) | None => Self::Unproven,
        }
    }
}

/// One incarnation whose record can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneEnvironment {
    pub env: EnvKey,
    /// `None` when the binding of the thread cannot be read.
    pub project: Option<ProjectKey>,
    pub state: Ownership,
    /// What the creates and forks of the incarnation alone show: [`Ownership::Owned`],
    /// [`Ownership::Unproven`] or [`Ownership::Unestablished`]. A close leaves it as it is.
    pub created: Ownership,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnershipTable {
    pub incarnations: BTreeMap<(ThreadKey, u32), LaneEnvironment>,
    /// Threads with an incarnation row that cannot be read: nothing is sent for them, even
    /// when none of their incarnations is in the table.
    pub quarantined_threads: BTreeSet<ThreadKey>,
    pub conditions: Vec<Condition>,
}

/// Derives the table of the owner of `provider` from the incarnations, starts and outcomes of
/// a restore, the current bindings, and the destroy and end records.
#[must_use]
pub fn derive(
    provider: CloudProviderKind,
    ledger: &CloudLedger,
    bindings: &[CloudBindingRead],
    records: &CloudOwnership,
) -> OwnershipTable {
    let mut table = OwnershipTable::default();
    let unreadable = read_unreadable(records, &mut table.conditions);
    for row in &ledger.incarnations {
        if let IncarnationRead::Unreadable {
            thread_id: Some(thread),
        } = row
        {
            table.quarantined_threads.insert(ThreadKey(thread.clone()));
        }
    }
    let bound: BTreeMap<&str, _> = bindings
        .iter()
        .filter_map(|read| match read {
            CloudBindingRead::Bound(binding) => Some((binding.thread_id.as_str(), binding)),
            CloudBindingRead::Unreadable { .. } => None,
        })
        .collect();

    let mut latest: BTreeMap<ThreadKey, u32> = BTreeMap::new();
    for row in &ledger.incarnations {
        let IncarnationRead::Readable(found) = row else {
            continue;
        };
        let thread = ThreadKey(found.thread_id.clone());
        let Some(env) = env_key(found.provider, &found.env_name) else {
            table.quarantined_threads.insert(thread);
            continue;
        };
        let newest = latest.entry(thread.clone()).or_insert(found.incarnation);
        *newest = (*newest).max(found.incarnation);

        let binding = bound.get(found.thread_id.as_str());
        let mut state = if env.provider == provider {
            Ownership::Unestablished
        } else {
            Ownership::OtherProvider
        };
        // A binding that is missing was not read as this thread's either.
        if binding.is_none()
            || table.quarantined_threads.contains(&thread)
            || unreadable.threads.contains(found.thread_id.as_str())
        {
            state = state.with(Ownership::Quarantined);
        }
        if binding.is_some_and(|binding| binding.destroy.is_some()) {
            state = state.with(Ownership::Closed);
        }
        if unreadable
            .environments
            .iter()
            .any(|(tag, name)| env_key(*tag, name).as_ref() == Some(&env))
        {
            state = state.with(Ownership::Ended(EndedBy::UnreadableRecord));
        }
        table.incarnations.insert(
            (thread, found.incarnation),
            LaneEnvironment {
                env,
                project: binding.map(|binding| ProjectKey(binding.project_key.clone())),
                state,
                created: Ownership::Unestablished,
            },
        );
    }
    for ((thread, incarnation), entry) in &mut table.incarnations {
        if latest
            .get(thread)
            .is_some_and(|newest| newest > incarnation)
        {
            entry.state = entry.state.with(Ownership::Superseded);
        }
    }

    apply_creates(&mut table, ledger);
    for read in &records.destroys {
        if let DestroyRead::Readable(record) = read
            && let DestroyTarget::Lane {
                thread_id,
                incarnation,
            } = &record.target
        {
            add(
                &mut table,
                (thread_id, *incarnation),
                (record.provider, &record.env_name),
                Ownership::Ended(EndedBy::DestroyRecorded),
            );
        }
    }
    for read in &records.ends {
        if let EnvEndRead::Readable(end) = read {
            add(
                &mut table,
                (&end.thread_id, end.incarnation),
                (end.provider, &end.env_name),
                Ownership::Ended(EndedBy::EndRecorded(end.cause)),
            );
        }
    }
    table
}

/// Adds the evidence of a row that names both the incarnation and its environment.
fn add(
    table: &mut OwnershipTable,
    (thread, incarnation): (&str, u32),
    (provider, name): (ProviderTag, &str),
    evidence: Ownership,
) {
    let key = (ThreadKey(thread.to_owned()), incarnation);
    if let Some(entry) = table.incarnations.get_mut(&key)
        && env_key(provider, name).as_ref() == Some(&entry.env)
    {
        entry.state = entry.state.with(evidence);
    }
}

fn apply_creates(table: &mut OwnershipTable, ledger: &CloudLedger) {
    let resolved: BTreeMap<u64, StartOutcomeTag> = ledger
        .outcomes
        .iter()
        .filter_map(|read| match read {
            OutcomeRead::Readable(record) if record.outcome != StartOutcomeTag::Unknown => {
                Some((record.op_id, record.outcome))
            }
            _ => None,
        })
        .collect();
    for read in &ledger.starts {
        if let StartRead::Readable(start) = read
            && matches!(start.kind, StartKindTag::Create | StartKindTag::Fork)
        {
            let shown = Ownership::of_create(resolved.get(&start.op_id).copied());
            let key = (ThreadKey(start.thread_id.clone()), start.incarnation);
            if let Some(entry) = table.incarnations.get_mut(&key)
                && env_key(start.provider, &start.env_name).as_ref() == Some(&entry.env)
            {
                entry.state = entry.state.with(shown);
                entry.created = entry.created.with(shown);
            }
        }
    }
}

/// What the unreadable destroy and end rows may be about.
struct Unreadable<'a> {
    /// Both the provider and the name can be read.
    environments: Vec<(ProviderTag, &'a str)>,
    /// The threads of rows that do not tell which environment they are about.
    threads: BTreeSet<&'a str>,
}

fn read_unreadable<'a>(
    records: &'a CloudOwnership,
    conditions: &mut Vec<Condition>,
) -> Unreadable<'a> {
    let mut unreadable = Unreadable {
        environments: Vec::new(),
        threads: BTreeSet::new(),
    };
    let mut halted = Vec::new();
    let mut row = |table, thread: &'a Option<String>, provider, name: &'a Option<String>, op_id| {
        match (provider, name) {
            (Some(provider), Some(name)) => unreadable.environments.push((provider, name)),
            _ => unreadable.threads.extend(thread.as_deref()),
        }
        conditions.push(Condition::UnreadableOwnershipRow {
            table,
            thread_id: thread.clone(),
            provider,
            env_name: name.clone(),
            op_id,
        });
    };
    for read in &records.destroys {
        if let DestroyRead::Unreadable {
            op_id,
            thread_id,
            provider,
            env_name,
        } = read
        {
            row("cloud_destroy_ops", thread_id, *provider, env_name, *op_id);
            if env_name.is_none() {
                let scope = thread_id
                    .as_ref()
                    .map_or(AutoDestroyScope::Install, |thread| {
                        AutoDestroyScope::Thread(ThreadKey(thread.clone()))
                    });
                if !halted.contains(&scope) {
                    halted.push(scope);
                }
            }
        }
    }
    for read in &records.ends {
        if let EnvEndRead::Unreadable {
            thread_id,
            provider,
            env_name,
        } = read
        {
            row("cloud_env_ends", thread_id, *provider, env_name, None);
        }
    }
    for read in &records.destroy_outcomes {
        if let DestroyOutcomeRead::Unreadable { op_id } = read {
            conditions.push(Condition::UnreadableOwnershipRow {
                table: "cloud_destroy_outcomes",
                thread_id: None,
                provider: None,
                env_name: None,
                op_id: *op_id,
            });
        }
    }
    conditions.extend(halted.into_iter().map(Condition::AutoDestroyHalted));
    unreadable
}
