//! Planned handoff can import observation endpoints without constructing a
//! model, task or executable recovery claim.
use super::*;
use crate::quiesce::ResumePolicy;
use crate::runtime::restart_transaction::archive_waiting_intent;
use storage::recovery::restart::{ArchivedWaitingReceipt, ArchivedWaitingThread, RestartMutation};

impl AgentRuntime {
    pub fn planned_archive_candidate(
        &self,
        id: &str,
    ) -> Result<Option<ArchivedWaitingThread>, RuntimeError> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        store
            .with_database(|db| {
                let Some(tx) = db.restart_for_manifest(id)? else {
                    return Ok(None);
                };
                let graph = db.recovery_graph_cas(&tx.metadata.restart_id, id)?;
                Ok(graph
                    .manifest
                    .members
                    .into_iter()
                    .filter(|m| m.resume)
                    .find_map(|m| {
                        let record: RunRecoveryRecord =
                            serde_json::from_str(&m.record_json).ok()?;
                        match record.recipe.policy {
                            ResumePolicy::CoreOwnedArchivedWaiting { thread } => Some(thread),
                            _ => None,
                        }
                    }))
            })
            .map_err(error)
    }

    /// True only after both durable retirement of the old graph and in-memory
    /// publication of its passive waiting endpoints. False selects the ordinary
    /// recovery path (which obtains its own current authority).
    pub fn retain_planned_archived_waiting(
        &self,
        id: &str,
        reservation: &crate::AutomaticActivationReservation,
        current: ArchivedWaitingThread,
    ) -> Result<bool, RuntimeError> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let Some(tx) = store
            .with_database(|db| db.restart_for_manifest(id))
            .map_err(error)?
        else {
            return Ok(false);
        };
        let graph = store
            .with_database(|db| db.recovery_graph_cas(&tx.metadata.restart_id, id))
            .map_err(error)?;
        let Some(root) = graph.manifest.members.iter().find(|m| m.resume) else {
            return Ok(false);
        };
        let record: RunRecoveryRecord = serde_json::from_str(&root.record_json).map_err(error)?;
        let ResumePolicy::CoreOwnedArchivedWaiting { thread } = &record.recipe.policy else {
            return Ok(false);
        };
        self.require_recovery_manifest(id)?;
        self.check_automatic_archive_reservation(reservation, id)?;
        let _dispatch = self.dispatch_registration_guard()?;
        if graph.manifest.members.iter().filter(|m| m.resume).count() != 1
            || record.parent.is_some()
            || record.root != record.run_id
            || root.run_id != thread.root_run_id
            || record.thread.as_ref() != Some(&thread.thread_id)
        {
            return Err(error("archive waiting component membership changed"));
        }
        if !thread.same_authority_scope(&current)
            || current.archive_revision < thread.archive_revision
        {
            return Err(error("archive waiting thread authority changed"));
        }
        let gates = graph
            .manifest
            .members
            .iter()
            .map(|m| {
                m.run_id
                    .parse()
                    .map(|run| self.stop_restore_gate(run))
                    .map_err(error)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let _stop = gates
            .iter()
            .map(|gate| {
                gate.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .collect::<Vec<_>>();
        let mut sources = Vec::new();
        for member in &graph.manifest.members {
            let record: RunRecoveryRecord =
                serde_json::from_str(&member.record_json).map_err(error)?;
            let (intent, bundle) = store
                .with_database(|db| {
                    let row = db.resume_intent(&member.run_id)?;
                    let bundle = db
                        .snapshot_bundle(&member.run_id)
                        .map_err(crate::restore::provenance::storage_error)?;
                    Ok((row, bundle))
                })
                .map_err(error)?;
            let row = intent.ok_or_else(|| error("missing archive intent"))?;
            let replay_allowed = storage::resume_intent::validate_replay(&row).map_err(error)?;
            let mut intent = ResumeIntent::decode(row).map_err(error)?;
            let bundle = bundle.ok_or_else(|| error("missing archive snapshot"))?;
            if record.run_id != intent.run_id
                || record.version != 1
                || record.run_id.to_string() != member.run_id
                || record.old_incarnation != member.incarnation
                || record.intent_revision != member.intent_revision
                || intent.incarnation != member.incarnation
                || record.parent != intent.parent_run_id
                || record.role != intent.role
                || record.root.to_string() != thread.root_run_id
                || record.thread.as_ref() != Some(&thread.thread_id)
                || record.next_message_id > store.next_recovery_message_id
                || record.recipe.lane.is_some()
                || record.recipe.goal_id.is_some()
                || record.recipe.team.is_some()
                || member
                    .snapshot
                    .as_ref()
                    .is_none_or(|s| !s.matches(&bundle.record))
                || (member.resume && !archive_waiting_intent(&intent))
                || (!member.resume && (intent.active || !record.waits.is_empty()))
            {
                return Err(error("invalid archive waiting member"));
            }
            if member.resume {
                crate::restore::validate_recovery_waits(&bundle.record, &record.waits)?;
            }
            if member.resume && !replay_allowed {
                intent.revoke_replay();
                intent.active = false;
                intent.resume_requested = false;
            }
            sources.push(RecoverySource {
                record,
                intent,
                bundle: Some(bundle),
                snapshot: member.snapshot.clone(),
            });
        }
        adopt::validate_graph_sources(&sources, &graph.manifest.edges)?;
        let mut relations = relations::PreparedRelations::prepare(&sources)?;
        relations.hold_for_archived_root(record.run_id);
        let receipt = ArchivedWaitingReceipt {
            thread: current.clone(),
            restart_id: graph.restart_id.clone(),
            capture_id: graph.capture_id.clone(),
            manifest_id: graph.manifest.manifest_id.clone(),
        };
        let mut endpoints = sources
            .iter()
            .map(|source| {
                let archive = source.intent.active.then(|| receipt.clone());
                relations.passive_endpoint(source, archive)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if endpoints
            .iter()
            .any(|(id, _)| self.inspect_agent(*id).is_ok())
        {
            return Err(error("archive waiting endpoint already exists"));
        }
        let result = store.handle.mutate_restart(
            tx.metadata.restart_id,
            Some(tx.revision),
            RestartMutation::RetainArchivedWaiting {
                graph: Box::new(graph.clone()),
                thread: current,
            },
        );
        if !store
            .with_database(|db| db.retained_archived_waiting(&graph))
            .map_err(error)?
        {
            return Err(result
                .err()
                .map_or_else(|| error("archive retention readback mismatch"), error));
        }
        self.shared
            .quiesce
            .adopt_unstarted(sources.iter().map(|s| s.intent.clone()));
        relations.publish(self, &mut endpoints);
        self.publish_replay_rejections(&sources);
        Ok(true)
    }
}
