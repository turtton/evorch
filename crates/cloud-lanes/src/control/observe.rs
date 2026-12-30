//! What one list of a provider says about the cap and about ownership.
//!
//! A list shows what was there when it was taken, so it applies to an environment only if
//! nothing was sent for it or written about it since. No list resolves a start: it yields no
//! [`Event::StartOutcome`].

use std::collections::{BTreeMap, BTreeSet};

use cloud::{EnvState, EnvironmentInfo, EnvironmentName};
use config::CloudProviderKind;
use storage::cloud_ledger::{LedgerNames, ProviderTag};

use super::EnvClass;
use super::ownership::{Ownership, OwnershipTable};
use crate::cap::{Attribution, EnvKey, Event, EvidenceToken, RunKey, ThreadKey};

/// What the owner of a provider knows when one of its lists arrives.
#[derive(Debug, Clone, Copy)]
pub struct ListContext<'a> {
    pub provider: CloudProviderKind,
    /// The number of this list; lists are numbered from 1 in the order they are sent.
    pub seq: u64,
    /// The number of the latest list already sent when an environment last changed.
    pub changed: &'a BTreeMap<EnvKey, u64>,
    /// Environments with an operation in flight or a write held back.
    pub busy: &'a BTreeSet<EnvKey>,
    /// What the cap counts as running.
    pub running: &'a BTreeMap<RunKey, Attribution>,
    pub owned: &'a OwnershipTable,
    pub names: &'a LedgerNames,
}

/// The environment of an incarnation that its lane owned, or created before it was closed,
/// and the list does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbsentEnvironment {
    pub thread: ThreadKey,
    pub incarnation: u32,
    pub env: EnvKey,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListPlan {
    /// Their ownership is to be recorded as ended.
    pub ended: Vec<AbsentEnvironment>,
    /// To be applied in one batch. The `NotRunning` of an ended environment whose end cannot
    /// be recorded yet waits with that write.
    pub events: Vec<Event>,
    /// The listed environments the ledger does not name.
    pub unattributed: Vec<RunKey>,
    /// The listed environments of this provider that the list applies to, with their state.
    pub observed: Vec<(EnvKey, EnvState)>,
}

/// Reads a complete list of the provider.
#[must_use]
pub fn plan_list(context: &ListContext<'_>, listed: &[EnvironmentInfo]) -> ListPlan {
    let projects: BTreeMap<&EnvKey, _> = context
        .owned
        .incarnations
        .values()
        .map(|entry| (&entry.env, entry.project.as_ref()))
        .collect();
    let applies = |key: &RunKey| match key {
        RunKey::Env(env) => {
            !context.busy.contains(env)
                && context
                    .changed
                    .get(env)
                    .is_none_or(|changed| *changed < context.seq)
        }
        RunKey::Opaque(_) => true,
    };
    let mut plan = ListPlan::default();
    let mut present = BTreeSet::new();
    for info in listed {
        let key = run_key(context.provider, info.id.as_str());
        let (project, named) = match &key {
            RunKey::Env(env) => (
                projects.get(env).copied().flatten(),
                projects.contains_key(env) || is_named(context.names, env),
            ),
            RunKey::Opaque(_) => (None, false),
        };
        if !named {
            plan.unattributed.push(key.clone());
        }
        present.insert(key.clone());
        if !applies(&key) {
            continue;
        }
        if let RunKey::Env(env) = &key {
            plan.observed.push((env.clone(), info.state));
        }
        plan.events.push(match info.state {
            EnvState::Asleep => Event::NotRunning { key },
            EnvState::Awake | EnvState::Transitioning | EnvState::Failed | EnvState::Unknown => {
                Event::Running {
                    key,
                    attribution: project.map_or(Attribution::Uncertain, |project| {
                        Attribution::Project(project.clone())
                    }),
                }
            }
        });
    }

    // A close does not take away what the lane created: it can still be found gone.
    let owned = context.owned.incarnations.iter().filter(|(_, entry)| {
        entry.state == Ownership::Owned
            || (entry.state == Ownership::Closed && entry.created == Ownership::Owned)
    });
    let mut absent: BTreeSet<RunKey> = context
        .running
        .keys()
        .filter(|key| match key {
            RunKey::Env(env) => env.provider == context.provider,
            RunKey::Opaque(_) => true,
        })
        .cloned()
        .collect();
    for ((thread, incarnation), entry) in owned {
        let key = RunKey::Env(entry.env.clone());
        if !present.contains(&key) && applies(&key) {
            plan.ended.push(AbsentEnvironment {
                thread: thread.clone(),
                incarnation: *incarnation,
                env: entry.env.clone(),
            });
        }
        absent.insert(key);
    }
    plan.events.extend(
        absent
            .into_iter()
            .filter(|key| !present.contains(key) && applies(key))
            .map(|key| Event::NotRunning { key }),
    );
    plan
}

/// What the ledger tells about the environments of one list.
#[derive(Debug, Clone, Copy)]
pub struct Classes<'a> {
    /// The environments of the readable incarnations.
    pub lanes: &'a BTreeMap<&'a EnvKey, (&'a ThreadKey, u32)>,
    /// The environments a person asked to destroy while no lane had them.
    pub disposed: &'a BTreeSet<EnvKey>,
    pub names: &'a LedgerNames,
    /// An incarnation row cannot be read.
    pub ambiguous: bool,
}

/// The class of a listed environment. `ours` says whether its name is one of this install.
#[must_use]
pub fn class_of(classes: &Classes<'_>, env: &EnvKey, ours: bool) -> EnvClass {
    if let Some(&(thread, incarnation)) = classes.lanes.get(env) {
        EnvClass::Lane {
            thread: thread.clone(),
            incarnation,
        }
    } else if classes.disposed.contains(env) {
        EnvClass::Disposed
    } else if is_named(classes.names, env) {
        EnvClass::RowOnly
    } else if ours {
        EnvClass::Orphan {
            ambiguous: classes.ambiguous,
        }
    } else {
        EnvClass::Foreign
    }
}

/// An ID that is no environment name is a key of its own.
fn run_key(provider: CloudProviderKind, id: &str) -> RunKey {
    EnvironmentName::new(id).map_or_else(
        |_| RunKey::Opaque(EvidenceToken(id.to_owned())),
        |name| RunKey::Env(EnvKey { provider, name }),
    )
}

fn is_named(names: &LedgerNames, env: &EnvKey) -> bool {
    let provider = match env.provider {
        CloudProviderKind::Fly => ProviderTag::Fly,
        CloudProviderKind::Local => ProviderTag::Local,
    };
    names
        .named
        .contains(&(provider.as_str().to_owned(), env.name.as_str().to_owned()))
}
