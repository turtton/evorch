//! Read-only cold admission checks. The writer still has to consume the seal,
//! and the ordinary recovery activation checks must run before publication.
use super::*;
use crate::{RunStore, restore::RestoredState};
use std::collections::BTreeMap;
use storage::recovery::restart::{
    RestartPhase,
    clean_stop::{ColdBoot, GenuineSeal},
    tools::RestartToolsEvidence,
};

#[derive(Debug)]
pub enum ColdComponentRejection {
    TransactionNeedsAttention {
        restart_id: String,
        reason: RuntimeError,
    },
    ComponentNeedsAttention(RuntimeError),
}

enum PlanBindings<'a> {
    Preview(&'a BTreeMap<RunId, String>),
    Live,
}

impl AgentRuntime {
    /// Claim reconstruction and activation must not bypass the cold checks just
    /// because the transaction has already consumed its seal.
    pub(super) fn validate_adopted_clean_component(
        &self,
        manifest_id: &str,
        authority: &CurrentRecoveryAuthority,
        models: &RecoveryModels,
    ) -> Result<(), RuntimeError> {
        let Some(adopted) = self.shared.cold_adoption.get() else {
            return Ok(());
        };
        self.require_recovery_manifest(manifest_id)?;
        let tx = self.read_adopted_recovery(false)?;
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        self.compare_clean_stop_component(
            adopted.boot.storage_evidence(),
            &adopted.seal,
            manifest_id,
            authority,
            models,
            PlanBindings::Live,
            store,
            &tx,
        )?;
        Ok(())
    }

    pub fn inspect_clean_stop_seals(
        &self,
        boot: &ColdBoot,
    ) -> Result<Vec<GenuineSeal>, RuntimeError> {
        if self.has_planned_restart_handoff() {
            return Err(error("planned successor cannot inspect cold authority"));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        store
            .with_database(|db| db.clean_stop_seals(boot))
            .map_err(error)
    }

    /// Uses current configuration and concrete model pins, not a RunConfig or
    /// catalog recovered from the old graph. `current_roots` is the host's
    /// independently checked binding for each thread-bound executable root
    /// of this component. It projects the catalog without publishing a binding.
    /// Neither the map nor the returned comparisons authorizes activation.
    pub fn validate_clean_stop_component(
        &self,
        boot: &ColdBoot,
        seal: &GenuineSeal,
        manifest_id: &str,
        authority: &CurrentRecoveryAuthority,
        models: &RecoveryModels,
        current_roots: &BTreeMap<RunId, String>,
    ) -> Result<Vec<RestartToolsEvidence>, ColdComponentRejection> {
        let reject = |reason| ColdComponentRejection::TransactionNeedsAttention {
            restart_id: seal.id().into(),
            reason,
        };
        if self.has_planned_restart_handoff() {
            return Err(reject(error(
                "planned successor cannot validate cold authority",
            )));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| reject(error("no run store")))?;
        let tx = storage::timed_startup_step(
            "cold_component.validate_before",
            Some(manifest_id),
            || store.with_database(|db| db.validate_clean_stop_current(boot, seal)),
        )
        .map_err(|err| reject(error(err)))?;
        let checked =
            storage::timed_startup_step("cold_component.compare", Some(manifest_id), || {
                self.compare_clean_stop_component(
                    boot,
                    seal,
                    manifest_id,
                    authority,
                    models,
                    PlanBindings::Preview(current_roots),
                    store,
                    &tx,
                )
            });
        // Recheck the whole cut even if current authority for one component
        // failed; a concurrently changed intent must not look component-local.
        storage::timed_startup_step("cold_component.validate_after", Some(manifest_id), || {
            store.with_database(|db| db.validate_clean_stop_current(boot, seal))
        })
        .map_err(|err| reject(error(err)))?;
        checked.map_err(ColdComponentRejection::ComponentNeedsAttention)
    }

    #[allow(clippy::too_many_arguments)]
    fn compare_clean_stop_component(
        &self,
        boot: &ColdBoot,
        seal: &GenuineSeal,
        manifest_id: &str,
        authority: &CurrentRecoveryAuthority,
        models: &RecoveryModels,
        bindings: PlanBindings<'_>,
        store: &RunStore,
        tx: &storage::recovery::restart::RestartTransaction,
    ) -> Result<Vec<RestartToolsEvidence>, RuntimeError> {
        let manifest = store
            .with_database(|db| db.clean_stop_manifest(tx, manifest_id))
            .map_err(error)?;
        let records = manifest
            .members
            .iter()
            .map(|member| {
                serde_json::from_str::<RunRecoveryRecord>(&member.record_json).map_err(error)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if super::super::recovery_graph::edges(&records) != manifest.edges {
            return Err(error("cold graph edge differs from the checkpoint"));
        }
        let expected = self.recovery_execution_members(manifest_id)?;
        if expected != authority.members.keys().copied().collect() {
            return Err(error("cold authority membership mismatch"));
        }
        let sealed_roots = records
            .iter()
            .filter(|r| expected.contains(&r.run_id) && r.parent.is_none() && r.run_id == r.root)
            .filter_map(|r| r.thread.as_ref().map(|thread| (r.run_id, thread.clone())))
            .collect::<BTreeMap<_, _>>();
        if let PlanBindings::Preview(current_roots) = &bindings
            && *current_roots != &sealed_roots
        {
            return Err(error("cold preview root bindings differ from the seal"));
        }
        models.validate_members(self, &expected)?;
        let mut checks = Vec::new();
        for (member, record) in manifest.members.iter().zip(&records) {
            let (row, bundle, old) = store
                .with_database(|db| {
                    Ok((
                        db.resume_intent(&member.run_id)?,
                        db.snapshot_bundle(&member.run_id)
                            .map_err(storage::StorageError::from)?,
                        db.restart_tool_snapshot(seal.id(), &member.run_id, &member.incarnation)?,
                    ))
                })
                .map_err(error)?;
            let row = row.ok_or_else(|| error("cold intent missing"))?;
            let replay_allowed = storage::resume_intent::validate_replay(&row).map_err(error)?;
            let intent = ResumeIntent::decode(row).map_err(error)?;
            if record.version != 1
                || record.run_id.to_string() != member.run_id
                || record.old_incarnation != member.incarnation
                || record.intent_revision != member.intent_revision
                || intent.run_id != record.run_id
                || intent.incarnation != member.incarnation
                || intent.parent_run_id != record.parent
                || intent.role != record.role
                || record.next_message_id > store.next_recovery_message_id
                || (member.resume != (intent.active && intent.stop_reason.is_none())
                    && !intent.terminal_replay_revoked())
                || !record.recipe.policy.core_owned()
                || record.recipe.goal_id.is_some()
            {
                return Err(error("cold member differs from capture"));
            }
            let expected_member = tx
                .expected
                .iter()
                .find(|expected| expected.run_id == member.run_id)
                .ok_or_else(|| error("cold member missing from sealed inventory"))?;
            match &expected_member.lane_id {
                None if record.clean_lane.is_none() && record.recipe.lane.is_none() => {}
                Some(id) => {
                    let lane = store.with_database(|db| db.lane(id)).map_err(error)?;
                    let lane = lane.ok_or_else(|| error("cold lane ledger missing"))?;
                    validate_clean_lane(record, &lane)?;
                }
                _ => return Err(error("cold lane witness missing or inconsistent")),
            }
            if let crate::quiesce::ResumePolicy::CoreOwnedArchivedWaiting { thread } =
                &record.recipe.policy
            {
                let current = store
                    .with_database(|db| {
                        db.waiting_thread_identity(&thread.thread_id, &thread.root_run_id)
                    })
                    .map_err(error)?;
                if !current.is_some_and(|(current, archived)| {
                    thread.same_authority_scope(&current)
                        && (if archived {
                            tx.phase != RestartPhase::Adopted
                                && current.archive_revision == thread.archive_revision
                        } else {
                            current.archive_revision > thread.archive_revision
                        })
                }) {
                    return Err(error("cold retained Waiting thread authority changed"));
                }
            }
            if member.resume && !replay_allowed {
                continue;
            }
            use super::super::restart_handoff::{
                predecessor_wire_snapshot, tool_snapshot, wire_tool_snapshot,
            };
            let old_tools = match (&intent.provider_input, old) {
                (None, None) => None,
                (Some(input), Some(old)) => {
                    let wire = predecessor_wire_snapshot(old.clone(), input)?;
                    Some((input, old, wire))
                }
                _ => return Err(error("cold provider input and tool evidence disagree")),
            };
            let Some(config) = authority.members.get(&record.run_id) else {
                continue;
            };
            let sealed_root = sealed_roots.get(&record.run_id).map(String::as_str);
            let plan_thread_bound = match bindings {
                PlanBindings::Preview(_) => {
                    let goals = self.goal_lock();
                    if goals
                        .roots
                        .get(&record.run_id)
                        .is_some_and(|thread| Some(thread.as_str()) != sealed_root)
                        || sealed_root.is_some_and(|thread| {
                            goals
                                .roots
                                .iter()
                                .any(|(root, bound)| *root != record.run_id && bound == thread)
                        })
                    {
                        return Err(error("cold preview conflicts with a live root binding"));
                    }
                    sealed_root.is_some()
                }
                PlanBindings::Live => {
                    let live_root = self.goal_thread(record.run_id);
                    if live_root.as_deref() != sealed_root {
                        return Err(error("cold live root binding differs from the seal"));
                    }
                    live_root.is_some()
                }
            };
            self.validate_recovery_config(record, config)?;
            let model = models.current(self, record.run_id, config)?;
            let role = Role::from_name(&record.role).map_err(error)?;
            crate::policy::authorize_child_role(record.parent, role)?;
            model.validate_checkpoint_compatibility(
                &crate::AgentInvocationContext {
                    run_id: member.run_id.clone(),
                    category: config.category.clone(),
                    review_basis: config.review_basis.clone(),
                    model_system_destination: record
                        .recipe
                        .descriptor
                        .as_ref()
                        .and_then(crate::restore::RunRestoreDescriptor::prepared_prompt_member),
                    model_preference: config.model_preference.clone(),
                    ..Default::default()
                },
                role,
                &intent.route_pins,
                intent.provider_input.as_ref(),
            )?;
            if intent.checkpoint.as_ref().is_some_and(|checkpoint| {
                checkpoint.boundary == crate::checkpoint::CheckpointBoundary::ToolsWaiting
            }) == record.waits.is_empty()
            {
                return Err(error("cold continuation boundary mismatch"));
            }
            let state = match (&member.snapshot, bundle.as_ref()) {
                (Some(receipt), Some(bundle)) if receipt.matches(&bundle.record) => {
                    Some(RestoredState::from_recovery_bundle(bundle, &record.waits)?)
                }
                (None, None) if intent.initial_input.is_some() && record.waits.is_empty() => None,
                _ => return Err(error("cold snapshot changed")),
            };
            let Some((input, old, old_wire)) = old_tools else {
                continue;
            };
            if state
                .as_ref()
                .and_then(|s| s.mcp_snapshot.as_ref())
                .is_some_and(|snapshot| !snapshot.tools.is_empty())
            {
                return Err(error(
                    "current consent and availability for external tools is not proven at cold boot",
                ));
            }
            let (candidate, catalog, policy) = self.restart_tool_candidate(
                record.run_id,
                input,
                config,
                role,
                record.parent,
                &model,
                state.as_ref().and_then(|s| s.mcp_snapshot.as_ref()),
                state.as_ref().and_then(|s| s.tool_descriptions.as_ref()),
                plan_thread_bound,
                record.thread.as_deref(),
                // The model check above verified this choice against the
                // reconstructed route pins, without installing them in the live model.
                Some(input.edit_tool),
                crate::restore::video_history_of(state.as_ref()),
                state
                    .as_ref()
                    .map(|state| state.image_targets.hidden())
                    .unwrap_or_default(),
            )?;
            let build = &boot.identity().build;
            if build == &tx.metadata.old_build {
                let new = tool_snapshot(&candidate, &catalog, &policy)?;
                if old.stable_context != new.stable_context {
                    return Err(error("cold stable provider context mismatch"));
                }
                if old.builtins != new.builtins {
                    return Err(error("same-build cold built-in catalog mismatch"));
                }
                if old.effective != new.effective {
                    return Err(error("same-build cold effective tool mismatch"));
                }
            }
            checks.push(
                RestartToolsEvidence::compare_with_role_grants(
                    member.run_id.clone(),
                    member.incarnation.clone(),
                    tx.metadata.old_build.clone(),
                    build.clone(),
                    old,
                    old_wire,
                    wire_tool_snapshot(&candidate, &catalog, &policy)?,
                    &role.withheld_common_tools(),
                    &crate::policy::reminder_grants(role),
                )
                .map_err(error)?,
            );
        }
        Ok(checks)
    }
}

fn validate_clean_lane(
    record: &crate::quiesce::RunRecoveryRecord,
    lane: &storage::lanes::LaneRecord,
) -> Result<(), RuntimeError> {
    if record.clean_lane.as_ref().is_some_and(|witness| {
        witness.id == lane.lane_id
            && witness.generation == lane.generation
            && witness.management_revision == lane.management_revision
            && witness.generation > 0
    }) && record.thread.as_deref() == Some(lane.thread_id.as_str())
        && record.recipe.lane == Some(lane.scope)
        && lane.start_blocked_reason.is_none()
        && lane.root_run_id.as_deref() == Some(record.root.to_string().as_str())
    {
        Ok(())
    } else {
        Err(error(
            "cold lane generation, management or start authority changed",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quiesce::{CleanLaneWitness, RecoveryRecipe, ResumePolicy};
    use event_bus::lane::{LaneBrief, LanePolicy, LaneScope};
    use storage::lanes::LaneRecord;

    #[test]
    fn cold_lane_requires_unchanged_generation_and_management_witness() {
        let root = RunId::new(19);
        let record = RunRecoveryRecord {
            version: 1,
            run_id: root,
            old_incarnation: "old".into(),
            intent_revision: 10,
            parent: None,
            root,
            thread: Some("thread".into()),
            project: None,
            role: "worker".into(),
            recipe: RecoveryRecipe {
                settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                policy: ResumePolicy::CoreOwned,
                goal_id: None,
                lane: Some(LaneScope::Lane),
                descriptor: None,
            },
            clean_lane: Some(CleanLaneWitness {
                id: "lane".into(),
                generation: 2,
                management_revision: 3,
            }),
            waits: vec![],
            deliveries: vec![],
            next_message_id: 1,
            completion: None,
            completion_generation: None,
            idle_turn_observed: false,
            auto_wakes: 0,
            user_reset_generation: 0,
            input_ids: vec![],
        };
        let lane: LaneRecord = LaneRecord {
            lane_id: "lane".into(),
            thread_id: "thread".into(),
            origin_thread_id: "old-thread".into(),
            origin_run_id: "lead".into(),
            creation_key: "call".into(),
            scope: LaneScope::Lane,
            lead_thread_id: None,
            policy: LanePolicy::Detached,
            management_revision: 3,
            detached_since_management_revision: Some(3),
            brief: LaneBrief {
                verification_requirements: Default::default(),
                objective: "test".into(),
                inputs: vec![],
                deliverables: vec![],
                acceptance_criteria: vec![],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: LanePolicy::Detached,
            },
            brief_revision: 1,
            start_seed: "unused".into(),
            start_blocked_reason: None,
            root_run_id: Some(root.to_string()),
            generation: 2,
            latest_report_seq: 0,
            created_at_ns: 0,
            updated_at_ns: 0,
            last_activity_at_ns: 0,
        };
        let mut record = serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        assert!(validate_clean_lane(&record, &lane).is_ok());
        for ledger in [
            LaneRecord {
                generation: 3,
                ..lane.clone()
            },
            LaneRecord {
                management_revision: 4,
                ..lane.clone()
            },
        ] {
            assert!(validate_clean_lane(&record, &ledger).is_err());
        }
        record.clean_lane = None;
        let json = serde_json::to_string(&record).unwrap();
        assert!(!json.contains("clean_lane"));
        let record = serde_json::from_str(&json).unwrap();
        assert!(validate_clean_lane(&record, &lane).is_err());
    }
}
