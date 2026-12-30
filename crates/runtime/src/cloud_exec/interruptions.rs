//! The ids a cloud run keeps for its tool calls, and which of them may still be sent
//! (ADR 0056 §10). Built on every platform, because a saved run carries the ledger.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

#[cfg(test)]
#[path = "interruptions_tests.rs"]
mod tests;

/// What a call is told when it was stopped or lost without a result. It asserts neither a
/// stop nor a normal end.
pub(crate) const ENVIRONMENT_INTERRUPTED: &str = "Interrupted: the call may have run in the cloud \
     environment and its outcome is unknown. Its termination has not been confirmed. It is not \
     sent again.";

pub(crate) const CLOUD_REUSED_TOOL_ID: &str = "A cloud run's model response reused a tool call \
     ID, so the response was not accepted and none of its calls ran.";

/// Call id to interruption id for every tool call a cloud run adopted into its history, as
/// saved with the run. It is not a list of calls that were interrupted, or sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloudInterruptionLedger {
    /// Another run that inherits the history does not inherit the ledger.
    pub run_id: String,
    pub calls: BTreeMap<String, String>,
}

/// The ledger of one running run. Locks are never held across an await.
#[derive(Debug, Default)]
pub(crate) struct CloudInterruptions {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    /// Append-only for the whole life of the run, across restores.
    issued: BTreeMap<String, String>,
    /// The calls of the current batch that may be sent, each once. Never saved.
    sendable: HashMap<String, String>,
}

impl CloudInterruptions {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The first id of a response that is repeated within it, used by the history, or
    /// already in the ledger.
    pub(crate) fn first_reused<'a>(
        &self,
        response: &'a [String],
        used: &HashSet<&str>,
    ) -> Option<&'a str> {
        let inner = self.lock();
        let mut seen = HashSet::new();
        response
            .iter()
            .map(String::as_str)
            .find(|id| !seen.insert(*id) || used.contains(id) || inner.issued.contains_key(*id))
    }

    /// Gives every call of an adopted response its id. Permission to send is not part of it.
    pub(crate) fn issue(&self, call_ids: &[String]) {
        let mut inner = self.lock();
        inner.sendable.clear();
        for call_id in call_ids {
            inner
                .issued
                .entry(call_id.clone())
                .or_insert_with(|| uuid::Uuid::new_v4().to_string());
        }
    }

    /// Permits each of these issued calls to be sent once. Only for a batch whose ids are
    /// saved.
    pub(crate) fn arm<'a>(&self, call_ids: impl IntoIterator<Item = &'a str>) {
        let mut inner = self.lock();
        for call_id in call_ids {
            if let Some(interruption) = inner.issued.get(call_id).cloned() {
                inner.sendable.insert(call_id.to_owned(), interruption);
            }
        }
    }

    /// The interruption id to send `call_id` under, at most once.
    pub(crate) fn take_sendable(&self, call_id: &str) -> Option<String> {
        self.lock().sendable.remove(call_id)
    }

    /// Ends the permissions of a batch that is over.
    pub(crate) fn expire_sendable(&self) {
        self.lock().sendable.clear();
    }

    pub(crate) fn call_ids(&self) -> HashSet<String> {
        self.lock().issued.keys().cloned().collect()
    }

    /// What to save with the run.
    pub(crate) fn ledger(&self, run_id: &str) -> Option<CloudInterruptionLedger> {
        let inner = self.lock();
        (!inner.issued.is_empty()).then(|| CloudInterruptionLedger {
            run_id: run_id.to_owned(),
            calls: inner.issued.clone(),
        })
    }

    /// The ids of a saved run. None of them may be sent.
    pub(crate) fn restore(ledger: &CloudInterruptionLedger) -> Self {
        Self {
            inner: Mutex::new(Inner {
                issued: ledger.calls.clone(),
                sendable: HashMap::new(),
            }),
        }
    }
}
