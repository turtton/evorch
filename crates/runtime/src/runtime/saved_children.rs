//! Observations are not registrations of execution authority. Only same-ID,
//! non-graph restore prepares these rows, and its registration publishes them.
use super::*;
use crate::quiesce::{ResumeIntent, StopReason};
use crate::restore::RunRestoreDescriptor;
use crate::{CorruptContextError, RunRestoreFailure};
use storage::recovery::restart::clean_stop::ColdExcludedChild;
use storage::resume_intent::REPLAY_SECRET_REASON;
use storage::{ChildSnapshotIdentity, ChildSnapshotMetadata, StorageError};

const CONSUMED: &str = "snapshot_consumed";
const NOT_RESTORED: &str = "保存済み snapshot に対応する実行は今回復旧されていません";

#[derive(Default)]
pub(crate) struct RunRegistry {
    entries: HashMap<RunId, RunEntry>,
    observed: HashMap<RunId, SavedChildObservation>,
    cold_exclusions: HashMap<RunId, ColdExcludedChild>,
}

impl std::ops::Deref for RunRegistry {
    type Target = HashMap<RunId, RunEntry>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl std::ops::DerefMut for RunRegistry {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

impl RunRegistry {
    /// Every execution/graph endpoint publication invalidates the old
    /// observation and startup diagnostic at the same linearization point.
    pub(super) fn insert(&mut self, id: RunId, entry: RunEntry) -> Option<RunEntry> {
        self.observed.remove(&id);
        self.cold_exclusions.remove(&id);
        self.entries.insert(id, entry)
    }

    pub(super) fn publish_saved_children(&mut self, children: PreparedSavedChildren) {
        for (id, mut child) in children.0 {
            if !self.entries.contains_key(&id) {
                let exclusion = self.cold_exclusions.get(&id).filter(|hint| {
                    hint.snapshot == child.snapshot
                        && Some(hint.incarnation.as_str()) == child.incarnation.as_deref()
                        && Some(hint.intent_revision) == child.intent_revision
                });
                if child.phase.is_none()
                    && child.reason.as_deref() != Some(CONSUMED)
                    && let Some(hint) = exclusion
                {
                    child.reason = Some(hint.member.reason.clone());
                }
                self.observed.insert(id, child);
            }
        }
    }

    /// Call only after the execution and admission lookups have missed.
    pub(super) fn saved_child(
        &self,
        runtime: &AgentRuntime,
        parent: RunId,
        id: RunId,
    ) -> Option<&SavedChildObservation> {
        self.observed.get(&id).filter(|child| {
            child.parent == parent
                && parent != id
                && runtime.deny_deleted_run(&id.to_string()).is_ok()
        })
    }
}

#[derive(Default)]
pub(crate) struct PreparedSavedChildren(Vec<(RunId, SavedChildObservation)>);

impl PreparedSavedChildren {
    /// Caller holds I -> A (and keeps them through publication).
    pub(super) fn fence(
        &mut self,
        intents: &HashMap<RunId, cancellation::SpawnIntent>,
        admissions: &HashMap<RunId, admission::Admission>,
    ) {
        self.0.retain(|(id, _)| {
            !admissions.contains_key(id)
                && intents.get(id).is_none_or(|intent| {
                    !intent.cancelled
                        && intent.paused_recovery.is_none()
                        && intent.execution.is_none()
                })
        });
    }
}

pub(super) struct SavedChildObservation {
    pub(super) parent: RunId,
    pub(super) role: Role,
    pub(super) category: Option<String>,
    pub(super) implementation_worker: bool,
    snapshot: ChildSnapshotIdentity,
    incarnation: Option<String>,
    intent_revision: Option<u64>,
    pub(super) phase: Option<AgentRunPhase>,
    pub(super) body: Option<String>,
    pub(super) reason: Option<String>,
    pub(super) cancelled: bool,
    pub(super) replay_revoked: bool,
}

impl AgentRuntime {
    /// Product cold startup calls this before enabling admission. Normal store
    /// opens and runtime-only restore cannot infer a matching historic cut.
    #[doc(hidden)]
    pub fn record_cold_excluded_children(&self, exclusions: Vec<ColdExcludedChild>) {
        lock_runs(&self.shared.runs).cold_exclusions = exclusions
            .into_iter()
            .filter_map(|hint| Some((hint.member.run_id.parse().ok()?, hint)))
            .collect();
    }

    pub(super) fn prepare_saved_children(
        &self,
        store: &crate::RunStore,
        parent: RunId,
    ) -> Result<PreparedSavedChildren, RuntimeError> {
        let mut children = Vec::new();
        let ids = store.direct_child_snapshot_ids(parent).map_err(|error| {
            RuntimeError::RunRestoreFailed {
                run_id: parent.to_string(),
                reason: RunRestoreFailure::CorruptContext(
                    CorruptContextError::snapshot_bundle_read(error),
                ),
            }
        })?;
        for id in ids {
            let Ok(id) = id else {
                tracing::warn!(%parent, failure = "header_decode", "saved child skipped");
                continue;
            };
            let Ok(child) = id.parse::<RunId>() else {
                tracing::warn!(%parent, failure = "run_id_decode", "saved child skipped");
                continue;
            };
            match read_saved_child(store, parent, child) {
                Ok(observation) => children.push((child, observation)),
                Err(failure) => tracing::warn!(%parent, %child, %failure, "saved child skipped"),
            }
        }
        Ok(PreparedSavedChildren(children))
    }
}

fn read_saved_child(
    store: &crate::RunStore,
    parent: RunId,
    child: RunId,
) -> Result<SavedChildObservation, &'static str> {
    let run = child.to_string();
    let ChildSnapshotMetadata {
        identity: snapshot,
        role,
        phase,
        config_json,
        intent,
        intent_revision,
        ..
    } = store
        .with_database(|db| db.child_snapshot_metadata(&run, &parent.to_string()))
        .map_err(read_failure)?
        .ok_or("missing_child")?;
    // The canonical reader resolved the descriptor under the same run ID key.
    // The descriptor's independent identity fields must still agree.
    let descriptor: RunRestoreDescriptor =
        serde_json::from_str(&config_json).map_err(|_| "descriptor_decode")?;
    if descriptor.role != role || descriptor.parent_run_id != Some(parent) {
        return Err("descriptor_identity");
    }
    let role = Role::from_name(&role).map_err(|_| "role")?;
    let intent = intent
        .map(ResumeIntent::decode)
        .transpose()
        .map_err(|_| "intent_decode")?;
    if intent.as_ref().is_some_and(|i| {
        i.run_id != child || i.parent_run_id != Some(parent) || i.role != descriptor.role
    }) {
        return Err("intent_identity");
    }
    let mut phase = match phase.as_str() {
        "Done" => Some(AgentRunPhase::Done),
        "Error" => Some(AgentRunPhase::Error),
        "Stopped" => Some(AgentRunPhase::Stopped),
        "Checkpoint" => None,
        _ => return Err("phase"),
    };
    let consumed = descriptor.non_restorable_reason.as_deref() == Some(CONSUMED);
    let replay_revoked = !consumed
        && phase.is_some()
        && intent
            .as_ref()
            .is_some_and(ResumeIntent::terminal_replay_revoked);
    let cancelled = !consumed
        && !replay_revoked
        && phase == Some(AgentRunPhase::Error)
        && intent
            .as_ref()
            .is_some_and(|i| i.stop_reason == Some(StopReason::Cancelled));
    let reason = if consumed {
        phase = None;
        Some(CONSUMED.into())
    } else if replay_revoked {
        phase = Some(AgentRunPhase::Error);
        Some(REPLAY_SECRET_REASON.into())
    } else if cancelled {
        Some(event_bus::CANCELLED_REASON.into())
    } else if phase.is_none() {
        let no_manifest = intent
            .as_ref()
            .zip(intent_revision)
            .is_some_and(|(intent, rev)| {
                intent.active
                    && store
                        .with_database(|db| {
                            db.intent_has_committed_manifest(&run, &intent.incarnation, rev)
                        })
                        .is_ok_and(|has_manifest| !has_manifest)
            });
        Some(
            if no_manifest {
                "NoCommittedManifest"
            } else {
                NOT_RESTORED
            }
            .into(),
        )
    } else {
        descriptor
            .end_cause
            .as_ref()
            .filter(|_| phase == Some(AgentRunPhase::Error))
            .map(crate::end_cause::EndCause::shown_reason)
    };
    let body = if phase == Some(AgentRunPhase::Done) {
        store
            .with_database(|db| db.child_snapshot_final_assistant(&run, &snapshot))
            .map_err(read_failure)?
            .map(|text| serde_json::from_str::<providers::Message>(&text))
            .transpose()
            .map_err(|_| "assistant_decode")?
            .and_then(|message| {
                crate::agent_loop::final_assistant_text(std::slice::from_ref(&message))
            })
    } else {
        None
    };
    Ok(SavedChildObservation {
        parent,
        role,
        category: descriptor.category,
        implementation_worker: descriptor.implementation_worker && !replay_revoked,
        snapshot,
        incarnation: intent.map(|i| i.incarnation),
        intent_revision,
        phase,
        body,
        reason,
        cancelled,
        replay_revoked,
    })
}

fn read_failure(error: StorageError) -> &'static str {
    match error {
        StorageError::ConversionRequired { .. } => "body_format",
        _ => "snapshot_read",
    }
}

#[cfg(test)]
mod tests;
