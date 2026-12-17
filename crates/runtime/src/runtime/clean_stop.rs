use super::*;
use crate::quiesce::{
    CleanStopCapture, DurableDeliveryState, RecoveryRecipe, ResumeIntent, ResumePolicy,
};
use std::collections::{BTreeMap, BTreeSet};
use storage::recovery::{
    RecoveryManifestRecord, RecoveryMemberRecord,
    restart::{
        RestartExpectedMember, RestartMutation, RestartPhase, RestartPurpose, RestartTransaction,
        clean_stop::{ExcludedMember, Inventory},
    },
};

impl AgentRuntime {
    pub async fn join_clean_stop_runs(&self) -> Result<(), RuntimeError> {
        if !self.clean_retiring() {
            return Err(RuntimeError::RestartBusy);
        }
        let admissions = self.join_clean_stop_admissions().await;
        let joins: Vec<_> = lock_runs(&self.shared.runs)
            .values_mut()
            .filter_map(|entry| entry._join.take())
            .collect();
        let mut failure = None;
        for join in joins {
            if let Err(error) = join.await {
                failure.get_or_insert_with(|| error.to_string());
            }
        }
        self.drain_clean_stop_dispatch().await?;
        failure.map_or(admissions, |reason| Err(clean_error(reason)))
    }

    /// Builds all partitions from a stable stopped dispatch epoch. Nothing in
    /// the exclusions can be used to reconstruct provider input or a recipe.
    pub fn write_clean_stop_capture(
        &self,
        capture: &CleanStopCapture,
        recipes: &std::collections::BTreeMap<RunId, RecoveryRecipe>,
        excluded_cli: &BTreeSet<RunId>,
        excluded_sdk: &BTreeSet<RunId>,
        mut tx: RestartTransaction,
    ) -> Result<RestartTransaction, RuntimeError> {
        self.validate_clean_stop_capture(capture)?;
        if !self.clean_retiring()
            || !self.clean_dispatch_drained()
            || tx.phase != RestartPhase::Preparing
            || tx.metadata.purpose != RestartPurpose::CleanStop
        {
            return Err(RuntimeError::RestartBusy);
        }
        use super::recovery_graph::{edges, snapshot_receipt};
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| clean_error("no run store"))?;
        let intents = self.shared.quiesce.live_capture_intents();
        let records = self.collect_recovery_records(recipes, Some(&intents))?;
        let all_members = records.iter().map(|r| r.run_id).collect::<BTreeSet<_>>();
        if records.iter().flat_map(|r| &r.deliveries).any(|d| {
            d.state != DurableDeliveryState::Consumed
                && (!all_members.contains(&d.sender) || !all_members.contains(&d.recipient))
        }) {
            return Err(clean_error(
                "unassigned delivery endpoint in clean-stop inventory",
            ));
        }
        let prior = store
            .with_database(|db| db.pending_adopted_restart_runs())
            .map_err(clean_error)?;
        let all_edges = edges(&records);
        let mut inventory = Inventory {
            members: records
                .iter()
                .map(|record| record.run_id.to_string())
                .collect(),
            edges: all_edges.clone(),
            excluded: Vec::new(),
        };
        let mut pending: BTreeMap<_, _> = records
            .into_iter()
            .map(|r| (r.run_id.to_string(), r))
            .collect();
        let mut expected = Vec::new();
        let mut snapshots = Vec::new();
        let mut manifests = Vec::new();
        while let Some((first, _)) = pending.first_key_value() {
            let first = first.clone();
            let mut ids = BTreeSet::from([first.clone()]);
            loop {
                let previous = ids.len();
                for edge in &all_edges {
                    if ids.contains(&edge.from) || ids.contains(&edge.to) {
                        ids.insert(edge.from.clone());
                        ids.insert(edge.to.clone());
                    }
                }
                if ids.len() == previous {
                    break;
                }
            }
            let mut component = ids
                .iter()
                .map(|id| {
                    pending
                        .remove(id)
                        .ok_or_else(|| clean_error("incomplete clean-stop graph"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let manifest_id = format!("{}/{}", tx.metadata.capture_id, first);
            let mut reason = super::restart_transaction::validate_complete_graph(&component)
                .is_err()
                .then_some("incomplete recovery component");
            let mut component_expected = Vec::new();
            let mut component_tools = Vec::new();
            let mut members = Vec::new();
            for record in &mut component {
                let intent = &intents[&record.run_id];
                let id = record.run_id.to_string();
                let root = record.root.to_string();
                let snapshot = snapshot_receipt(intent);
                let resume =
                    intent.active && intent.stop_reason.is_none() && !intent.replay_secret_detected;
                let settled_cancelled_descendant =
                    settled_cancelled_descendant(record.run_id, record.root, intent);
                let lane = store
                    .with_database(|db| {
                        record
                            .thread
                            .as_deref()
                            .map(|thread| db.lane_by_thread(thread))
                            .transpose()
                            .map(Option::flatten)
                    })
                    .map_err(clean_error)?;
                let lane_id = lane.as_ref().map(|lane| lane.lane_id.clone());
                record.clean_lane = lane.as_ref().map(|lane| crate::quiesce::CleanLaneWitness {
                    id: lane.lane_id.clone(),
                    generation: lane.generation,
                    management_revision: lane.management_revision,
                });
                if tools::ToolExecutor::nested_dispatch_excluded(&self.event_bus(), &id) {
                    reason.get_or_insert(
                        "nested dispatch could not be joined to its original provider call",
                    );
                } else if excluded_cli.contains(&record.run_id)
                    || excluded_cli.contains(&record.root)
                {
                    reason.get_or_insert("CLI-owned execution cannot be resumed in a new process");
                } else if excluded_sdk.contains(&record.run_id)
                    || excluded_sdk.contains(&record.root)
                {
                    reason.get_or_insert("Claude Agent SDK session not confirmed stopped");
                } else if prior.contains(&id) {
                    reason.get_or_insert("prior adopted recovery pending");
                } else if capture.running_shells.contains(&record.run_id) {
                    reason.get_or_insert("shell active at end of natural wait");
                } else if !record.recipe.policy.core_owned()
                    || record.recipe.goal_id.is_some()
                    || record.recipe.lane.is_some() != lane.is_some()
                    || lane.as_ref().is_some_and(|l| {
                        l.generation == 0
                            || l.start_blocked_reason.is_some()
                            || l.root_run_id.as_deref() != Some(root.as_str())
                    })
                {
                    reason.get_or_insert("current core ownership or lane ledger unconfirmed");
                } else if self.deny_deleted_run(&id).is_err()
                    || (intent
                        .stop_reason
                        .is_some_and(|stop| stop != crate::quiesce::StopReason::Terminal)
                        && !settled_cancelled_descendant)
                {
                    reason.get_or_insert("explicit Stop, disconnect or deletion");
                } else if resume
                    && !self.clean_stop_ack_is_current(capture, intent)
                    && !matches!(
                        record.recipe.policy,
                        ResumePolicy::CoreOwnedArchivedWaiting { .. }
                    )
                {
                    reason.get_or_insert("safe point not acknowledged");
                }
                if let ResumePolicy::CoreOwnedArchivedWaiting { thread } = &record.recipe.policy
                    && (if record.run_id == record.root {
                        !resume
                            || !super::restart_transaction::archive_waiting_intent(intent)
                            || store
                                .with_database(|db| {
                                    db.archived_waiting_thread(
                                        &thread.thread_id,
                                        &thread.root_run_id,
                                    )
                                })
                                .map_err(clean_error)?
                                .as_ref()
                                != Some(thread)
                    } else {
                        // Archive authority retains only the root, but terminal
                        // descendants remain part of its durable graph.
                        intent.active
                            || intent.stop_reason != Some(crate::quiesce::StopReason::Terminal)
                    })
                {
                    reason.get_or_insert("archived Waiting receipt not current");
                }
                let pending = self
                    .entry(record.run_id)
                    .ok()
                    .map(|entry| entry.user_inbox.pending_prompt_ids())
                    .unwrap_or_default();
                let (durable, bundle) = store
                    .with_database(|db| {
                        Ok((
                            db.resume_intent(&id)?,
                            db.snapshot_bundle(&id)
                                .map_err(storage::StorageError::from)?,
                        ))
                    })
                    .map_err(clean_error)?;
                if reason.is_none() {
                    match (&snapshot, bundle.as_ref()) {
                        (Some(receipt), Some(bundle)) if receipt.matches(&bundle.record) => {
                            if !resume
                                && !matches!(
                                    bundle.record.terminal_phase.as_str(),
                                    "Done" | "Error" | "Stopped"
                                )
                            {
                                reason.get_or_insert("terminal snapshot not current");
                            }
                            if crate::restore::RestoredState::from_recovery_bundle(
                                bundle,
                                &record.waits,
                            )
                            .is_err()
                            {
                                reason
                                    .get_or_insert("snapshot shutdown or wait provenance unproven");
                            }
                        }
                        (None, None)
                            if resume
                                && intent.initial_input.is_some()
                                && record.waits.is_empty() => {}
                        _ => {
                            reason.get_or_insert("snapshot receipt not current");
                        }
                    }
                }
                if reason.is_none() {
                    let checked = store
                        .with_database(|db| {
                            super::follow_up_recovery::accepted(
                                db,
                                intent,
                                &root,
                                bundle.as_ref().map(|b| &b.record),
                            )
                        })
                        .map_err(clean_error)?;
                    if !super::follow_up_recovery::matches(&pending, &checked)
                        || (!checked.is_empty() && snapshot.is_none())
                    {
                        reason.get_or_insert("pending follow-up cut changed");
                    }
                }
                if reason.is_none() {
                    let durable = ResumeIntent::decode(
                        durable.ok_or_else(|| clean_error("missing clean capture intent"))?,
                    )
                    .map_err(clean_error)?;
                    if let Some(input) = durable.provider_input.as_ref() {
                        let executor = self.shared.executor.lock().unwrap().clone();
                        let catalog = self
                            .validated_restart_builtin_catalog(&executor, &input.request.tools)?;
                        let role = Role::from_name(&record.role).map_err(clean_error)?;
                        let policy = super::restart_handoff::policy_fingerprint(
                            &self.execution_policy_for_thread(role, record.thread.as_deref()),
                        )?;
                        let snapshot =
                            super::restart_handoff::tool_snapshot(input, &catalog, &policy)?;
                        component_tools.push(RestartMutation::CaptureTools {
                            run_id: id.clone(),
                            incarnation: record.old_incarnation.clone(),
                            snapshot,
                        });
                    }
                }
                component_expected.push(RestartExpectedMember {
                    run_id: id.clone(),
                    incarnation: record.old_incarnation.clone(),
                    root_run_id: root,
                    thread_id: record.thread.clone(),
                    intent_revision: record.intent_revision,
                    snapshot: snapshot.clone(),
                    clean_snapshot_header_revision: bundle.as_ref().map(|b| b.header_revision),
                    pending_follow_up_ids: pending,
                    lane_id,
                });
                members.push(RecoveryMemberRecord {
                    run_id: id,
                    incarnation: record.old_incarnation.clone(),
                    intent_revision: record.intent_revision,
                    snapshot,
                    resume,
                    record_json: serde_json::to_string(record).map_err(clean_error)?,
                });
            }
            if reason.is_none() && !members.iter().any(|m| m.resume) {
                reason = Some("no runnable or retained waiting member");
            }
            if let Some(reason) = reason {
                inventory
                    .excluded
                    .extend(component_expected.into_iter().map(|m| ExcludedMember {
                        run_id: m.run_id,
                        root_run_id: m.root_run_id,
                        thread_id: m.thread_id,
                        lane_id: m.lane_id,
                        component_id: manifest_id.clone(),
                        reason: reason.into(),
                    }));
            } else {
                expected.extend(component_expected);
                snapshots.extend(component_tools);
                manifests.push(RestartMutation::SaveComponent(RecoveryManifestRecord {
                    manifest_id,
                    schema_version: 2,
                    committed: false,
                    superseded: false,
                    edges: edges(&component),
                    members,
                }));
            }
        }
        let id = tx.metadata.restart_id.clone();
        for mutation in std::iter::once(RestartMutation::BeginCleanCapture {
            expected,
            inventory,
        })
        .chain(manifests)
        .chain(snapshots)
        .chain(std::iter::once(RestartMutation::Commit))
        {
            self.validate_clean_stop_capture(capture)?;
            tx = store
                .handle
                .mutate_restart(id.clone(), Some(tx.revision), mutation)
                .map_err(clean_error)?;
        }
        Ok(tx)
    }
}

/// A descendant its own tree cancelled earlier and that has since ended. Its component is still
/// recoverable: the member is sealed as terminal (`resume` is false) instead of excluding it.
/// A cancelled or stopped root, a member still stopping (`active`), a Stop or disconnect, and a
/// pending Continue keep excluding the component.
fn settled_cancelled_descendant(run: RunId, root: RunId, intent: &ResumeIntent) -> bool {
    run != root
        && !intent.active
        && !intent.resume_requested
        && intent.stop_reason == Some(crate::quiesce::StopReason::Cancelled)
}

fn clean_error(reason: impl ToString) -> RuntimeError {
    crate::quiesce::runtime::error(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quiesce::{ResumeWait, StopReason};

    fn intent(
        run: RunId,
        active: bool,
        resume_requested: bool,
        stop: Option<StopReason>,
    ) -> ResumeIntent {
        ResumeIntent {
            version: 1,
            run_id: run,
            incarnation: "incarnation".into(),
            parent_run_id: None,
            role: "worker".into(),
            wait: ResumeWait::SafePoint,
            initial_input: None,
            inputs: Vec::new(),
            active,
            replay_secret_detected: false,
            resume_requested,
            stop_reason: stop,
            checkpoint: None,
            snapshot: None,
            tool_intent: Vec::new(),
            provider_input: None,
            boundary_pending: false,
            responses_replay: Default::default(),
            compactions: Vec::new(),
            route_pins: Vec::new(),
        }
    }

    // Given: member intents of a clean-stop graph whose root is `root`
    // When: the exclusion exception for a cancelled descendant is evaluated
    // Then: only an ended, non-root member cancelled by its own tree with no pending Continue
    //       qualifies; every other stop reason and state keeps excluding its component
    #[test]
    fn only_an_ended_cancelled_descendant_is_settled() {
        let (root, child) = (RunId::new(1), RunId::new(2));
        let cancelled = Some(StopReason::Cancelled);
        assert!(settled_cancelled_descendant(
            child,
            root,
            &intent(child, false, false, cancelled)
        ));
        assert!(!settled_cancelled_descendant(
            root,
            root,
            &intent(root, false, false, cancelled)
        ));
        assert!(!settled_cancelled_descendant(
            child,
            root,
            &intent(child, true, false, cancelled)
        ));
        assert!(!settled_cancelled_descendant(
            child,
            root,
            &intent(child, false, true, cancelled)
        ));
        for stop in [
            None,
            Some(StopReason::OperatorStopped),
            Some(StopReason::CliDisconnected),
            Some(StopReason::Terminal),
        ] {
            assert!(
                !settled_cancelled_descendant(child, root, &intent(child, false, false, stop)),
                "{stop:?}"
            );
        }
    }
}
