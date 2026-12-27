//! Capture and planning only. Activation deliberately belongs to PR 06b/06c.
use super::*;
use crate::quiesce::*;
use std::collections::{BTreeMap, BTreeSet};
use storage::recovery::{
    RecoveryClaimLoad, RecoveryLoad, RecoveryManifestRecord, RecoveryMemberRecord,
};

fn graph_error(reason: impl ToString) -> RuntimeError {
    crate::quiesce::runtime::error(reason)
}
fn planned_runs(store: &crate::RunStore, manifest_id: &str) -> Result<Vec<RunId>, RuntimeError> {
    Ok(store
        .with_database(|db| db.recovery_manifest_run_ids(manifest_id))
        .map_err(graph_error)?
        .into_iter()
        .filter_map(|id| id.parse::<RunId>().ok())
        .collect())
}
pub(super) fn snapshot_receipt(intent: &ResumeIntent) -> Option<storage::RunContextReceipt> {
    intent
        .checkpoint
        .as_ref()
        .map(|c| &c.snapshot)
        .or(intent.snapshot.as_ref())
        .and_then(|s| match s {
            crate::checkpoint::SnapshotReference::RunContext { receipt } => Some(receipt.clone()),
            _ => None,
        })
}
pub(super) fn edges(records: &[RunRecoveryRecord]) -> Vec<RecoveryEdge> {
    let mut edges = BTreeSet::new();
    let captured: BTreeSet<_> = records.iter().map(|record| record.run_id).collect();
    for r in records {
        if let Some(parent) = r.parent {
            edges.insert((
                parent.to_string(),
                r.run_id.to_string(),
                "parent".to_string(),
            ));
        }
        for wait in &r.waits {
            for target in &wait.targets {
                edges.insert((
                    wait.requester.to_string(),
                    target.to_string(),
                    "wait".into(),
                ));
            }
        }
        for d in &r.deliveries {
            // Consumed receipts are historical evidence, not a live dependency.
            if d.state == DurableDeliveryState::Consumed {
                continue;
            }
            if !captured.contains(&d.sender) || !captured.contains(&d.recipient) {
                tracing::warn!(
                    run_id=%r.run_id, sender=%d.sender, recipient=%d.recipient,
                    state=?d.state, code="RecoveryDeliveryEndpointMissing",
                    "delivery retained without a graph edge: endpoint was not captured"
                );
                continue;
            }
            edges.insert((
                d.sender.to_string(),
                d.recipient.to_string(),
                "delivery".into(),
            ));
        }
    }
    edges
        .into_iter()
        .map(|(from, to, kind)| RecoveryEdge { from, to, kind })
        .collect()
}
pub(super) fn root_of(
    run: RunId,
    intents: &BTreeMap<RunId, ResumeIntent>,
) -> Result<RunId, RuntimeError> {
    let mut current = run;
    let mut seen = BTreeSet::new();
    loop {
        if !seen.insert(current) {
            return Err(graph_error("cyclic recovery parent graph"));
        }
        match intents
            .get(&current)
            .ok_or_else(|| graph_error("missing recovery parent"))?
            .parent_run_id
        {
            Some(parent) => current = parent,
            None => return Ok(current),
        }
    }
}
fn delivery(
    q: &crate::mailbox::QueuedMessage,
    state: DurableDeliveryState,
    sequence: u64,
) -> Result<DurableDelivery, RuntimeError> {
    use crate::mailbox::completion::MessageOrigin;
    let notice = match &q.origin {
        MessageOrigin::Explicit => DurableNotice::Explicit,
        MessageOrigin::CompletionNotice(n) => DurableNotice::Completion {
            child: n.child,
            recipient: n.recipient,
            generation: n.generation,
            observed: n.observed(),
        },
        MessageOrigin::QuestionNotice(n) => DurableNotice::Question {
            id: n.id.clone(),
            parent: n.parent,
            child: n.child,
            blocking: n.blocking,
            observed: n.observed(),
            admitted: n.admitted.load(Ordering::Acquire),
            paused: n.paused.load(Ordering::Acquire),
        },
    };
    Ok(DurableDelivery {
        message_id: q.message.message_id.clone(),
        sender: match &q.origin {
            MessageOrigin::QuestionNotice(n) => {
                if q.message.sender_run_id != "runtime" {
                    return Err(graph_error("question notice body sender mismatch"));
                }
                n.child
            }
            _ => q.message.sender_run_id.parse().map_err(graph_error)?,
        },
        recipient: q.message.recipient_run_id.parse().map_err(graph_error)?,
        sequence,
        state,
        consumed_receipt: None,
        notice,
        message: Some(q.message.clone()),
    })
}
impl AgentRuntime {
    /// Non-destructive capture after restart quiescence and dispatch drain.
    /// The adapter MUST explicitly supply ownership/configuration references.
    /// Missing recipes remain Unsupported rather than guessing CoreOwned.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn capture_recovery_records(
        &self,
        fence: &DispatchDrainFence,
        recipes: &BTreeMap<RunId, RecoveryRecipe>,
    ) -> Result<Vec<RunRecoveryRecord>, RuntimeError> {
        self.capture_records_impl(fence, recipes, None)
    }
    pub(super) fn capture_records_impl(
        &self,
        fence: &DispatchDrainFence,
        recipes: &BTreeMap<RunId, RecoveryRecipe>,
        expected: Option<&BTreeMap<RunId, ResumeIntent>>,
    ) -> Result<Vec<RunRecoveryRecord>, RuntimeError> {
        let _capture = self
            .shared
            .quiesce
            .checkpoint_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.begin_recovery_capture(fence)?;
        if self.quiesce_state() != QuiesceState::Checkpointed
            || !self.dispatch_drained()
            || !self.shared.dispatch_tails.capture_valid()
        {
            return Err(graph_error(
                "recovery capture requires Checkpointed and dispatch drain",
            ));
        }
        self.collect_recovery_records(recipes, expected)
    }

    pub(super) fn collect_recovery_records(
        &self,
        recipes: &BTreeMap<RunId, RecoveryRecipe>,
        expected: Option<&BTreeMap<RunId, ResumeIntent>>,
    ) -> Result<Vec<RunRecoveryRecord>, RuntimeError> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| graph_error("no run store"))?;
        let (intents, revisions) =
            store
                .with_database(|db| {
                    let mut intents = BTreeMap::new();
                    let mut revisions = BTreeMap::new();
                    // The scan and the revision reads below stay in this one database
                    // access. Only rows that can matter are kept: with an expected set that
                    // is exactly its members (another row, however large or damaged, is
                    // not this capture's business); without one, every row.
                    let mut kept = Vec::new();
                    db.for_each_recovery_intent(|load| {
                        if let Some(expected) = expected
                            && !load
                                .0
                                .as_ref()
                                .and_then(|id| id.parse().ok())
                                .is_some_and(|id| expected.contains_key(&id))
                        {
                            return;
                        }
                        kept.push(load);
                    })?;
                    for (_, row) in kept {
                        if expected.is_some() && row.is_err() {
                            return Err(storage::StorageError::Serialization(
                                "corrupt expected intent".into(),
                            ));
                        }
                        let Ok(row) = row else { continue };
                        let id = row.run_id.clone();
                        let decoded = ResumeIntent::decode(row);
                        if expected.is_some() && decoded.is_err() {
                            return Err(storage::StorageError::Serialization(
                                "corrupt expected intent payload".into(),
                            ));
                        }
                        let Ok(intent) = decoded else { continue };
                        // ChatRequest has process-local serde-skipped fields. Compare
                        // the complete durable projection, not those unsent handles.
                        if let Some(expected) = expected
                            && expected
                                .get(&intent.run_id)
                                .map(serde_json::to_value)
                                .transpose()
                                .map_err(|e| storage::StorageError::Serialization(e.to_string()))?
                                != Some(serde_json::to_value(&intent).map_err(|e| {
                                    storage::StorageError::Serialization(e.to_string())
                                })?)
                        {
                            return Err(storage::StorageError::Serialization(
                                "expected intent changed".into(),
                            ));
                        }
                        let Some(revision) = db.resume_intent_revision(&id).ok().flatten() else {
                            continue;
                        };
                        revisions.insert(intent.run_id, revision);
                        intents.insert(intent.run_id, intent);
                    }
                    Ok((intents, revisions))
                })
                .map_err(graph_error)?;
        if let Some(expected) = expected
            && expected.len() != intents.len()
        {
            return Err(graph_error("expected member missing"));
        }
        let runs = lock_runs(&self.shared.runs);
        let held = self
            .shared
            .held_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let wakes = self
            .shared
            .auto_wakes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resets = self
            .shared
            .wake_reset_generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sent = self
            .shared
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut records = Vec::new();
        for intent in intents.values() {
            let Ok(root) = root_of(intent.run_id, &intents) else {
                if expected.is_some() {
                    return Err(graph_error("incomplete expected parent component"));
                }
                tracing::warn!(run_id=%intent.run_id,"incomplete parent component excluded from recovery capture");
                continue;
            };
            let mut recipe = recipes
                .get(&intent.run_id)
                .or_else(|| recipes.get(&root))
                .cloned()
                .unwrap_or(RecoveryRecipe {
                    settings_reference: String::new(),
                    policy: ResumePolicy::Unsupported,
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                });
            recipe.policy = recipes
                .get(&root)
                .map(|r| r.policy.clone())
                .unwrap_or_default();
            let snapshot = match store
                .with_database(|db| db.run_context(&intent.run_id.to_string()))
            {
                Ok(snapshot) => snapshot,
                Err(_) => {
                    if expected.is_some() {
                        return Err(graph_error("unreadable expected snapshot"));
                    }
                    tracing::warn!(run_id=%intent.run_id, "unreadable snapshot excluded from recovery capture");
                    continue;
                }
            };
            if let Some(snapshot) = snapshot {
                let Ok(descriptor) = serde_json::from_str(&snapshot.config_json) else {
                    if expected.is_some() {
                        return Err(graph_error("corrupt expected snapshot descriptor"));
                    }
                    tracing::warn!(run_id=%intent.run_id, "corrupt snapshot descriptor excluded from recovery capture");
                    continue;
                };
                recipe.descriptor = Some(descriptor);
            }
            let descriptor = recipe.descriptor.as_ref();
            let waits = descriptor
                .map(|d| d.recovery_waits.clone())
                .unwrap_or_default();
            if intent
                .checkpoint
                .as_ref()
                .is_some_and(|c| c.boundary == crate::checkpoint::CheckpointBoundary::ToolsWaiting)
                != !waits.is_empty()
            {
                return Err(graph_error(
                    "intent/descriptor ToolsWaiting boundary mismatch",
                ));
            }
            let mut deliveries = Vec::new();
            if let Some(entry) = runs.get(&intent.run_id) {
                for (index, q) in entry.mailbox.recovery_messages().iter().enumerate() {
                    deliveries.push(delivery(q, DurableDeliveryState::Mailbox, index as u64)?);
                }
            }
            if let Some(messages) = held.get(&intent.run_id) {
                for (index, q) in messages.iter().enumerate() {
                    deliveries.push(delivery(q, DurableDeliveryState::Held, index as u64)?);
                }
            }
            let pending_ids: BTreeSet<_> =
                deliveries.iter().map(|d| d.message_id.clone()).collect();
            let mut consumed: Vec<_> = sent
                .iter()
                .filter(|(id, record)| {
                    record.recipient == intent.run_id && !pending_ids.contains(*id)
                })
                .collect();
            consumed.sort_by(|a, b| a.0.cmp(b.0));
            for (sequence, (id, record)) in consumed.into_iter().enumerate() {
                deliveries.push(DurableDelivery {
                    message_id: id.clone(),
                    sender: record.sender,
                    recipient: record.recipient,
                    sequence: sequence as u64,
                    state: DurableDeliveryState::Consumed,
                    consumed_receipt: Some(id.clone()),
                    notice: DurableNotice::Explicit,
                    message: None,
                });
            }
            let completion = runs
                .get(&intent.run_id)
                .filter(|e| e.completion_notice.observed())
                .map(|e| ObservedGeneration {
                    id: e.completion_notice.child.to_string(),
                    generation: e.completion_notice.generation,
                });
            records.push(RunRecoveryRecord {
                version: 1,
                run_id: intent.run_id,
                old_incarnation: intent.incarnation.clone(),
                intent_revision: revisions[&intent.run_id],
                parent: intent.parent_run_id,
                root,
                thread: descriptor
                    .and_then(|d| d.thread_id.clone())
                    .or_else(|| self.goal_thread(intent.run_id)),
                project: descriptor.and_then(|d| d.project_root.clone()),
                role: intent.role.clone(),
                recipe,
                clean_lane: None,
                waits,
                deliveries,
                next_message_id: self.shared.next_message_id.load(Ordering::Acquire),
                completion,
                completion_generation: runs
                    .get(&intent.run_id)
                    .map(|entry| entry.completion_notice.generation),
                idle_turn_observed: runs
                    .get(&intent.run_id)
                    .and_then(|entry| entry.idle_turn.as_ref())
                    .is_some_and(|turn| turn.notice.observed()),
                auto_wakes: wakes.get(&root).copied().unwrap_or_default(),
                user_reset_generation: resets.get(&root).copied().unwrap_or_default(),
                input_ids: intent
                    .initial_input
                    .iter()
                    .chain(intent.inputs.iter())
                    .map(|i| i.id.clone())
                    .collect(),
            });
        }
        Ok(records)
    }
    /// Persist weakly connected components. A component's partial capture never
    /// becomes executable; a failed commit leaves explicit Preparing evidence.
    ///
    /// `capture_id` MUST be unique for every attempt, including retries (PR 07).
    /// Components commit independently: Err does not roll back earlier successes,
    /// and later healthy components are still attempted. On Err, inspect durable
    /// manifests / recovery_plan to discover committed IDs before retrying with a
    /// new capture_id; the error itself does not return those IDs.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn save_recovery_graph(
        &self,
        capture_id: &str,
        records: &[RunRecoveryRecord],
    ) -> Result<Vec<String>, RuntimeError> {
        self.save_recovery_graph_inner(capture_id, records, None)
    }
    pub(super) fn save_recovery_graph_inner(
        &self,
        capture_id: &str,
        records: &[RunRecoveryRecord],
        mut restart: Option<(&str, &mut u64)>,
    ) -> Result<Vec<String>, RuntimeError> {
        let _capture = self
            .shared
            .quiesce
            .checkpoint_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.quiesce_state() != QuiesceState::Checkpointed
            || !self.dispatch_drained()
            || !self.shared.dispatch_tails.capture_valid()
        {
            return Err(graph_error(
                "recovery commit requires Checkpointed and dispatch drain",
            ));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| graph_error("no run store"))?;
        let mut pending: BTreeMap<RunId, &RunRecoveryRecord> =
            records.iter().map(|r| (r.run_id, r)).collect();
        if pending.len() != records.len() {
            return Err(graph_error("duplicate recovery run"));
        }
        let all_edges = edges(records);
        let mut manifests = Vec::new();
        let mut failure = None;
        while let Some((&first, _)) = pending.first_key_value() {
            let mut ids = BTreeSet::from([first]);
            loop {
                let old = ids.len();
                for e in &all_edges {
                    let a: RunId = e.from.parse().map_err(graph_error)?;
                    let b: RunId = e.to.parse().map_err(graph_error)?;
                    if ids.contains(&a) || ids.contains(&b) {
                        ids.insert(a);
                        ids.insert(b);
                    }
                }
                if old == ids.len() {
                    break;
                }
            }
            let saved = (|| -> Result<String, RuntimeError> {
                // Always remove this whole component, including when a dangling
                // endpoint sorts before its first real member. Otherwise a bad
                // edge would leave the cursor on the same component forever.
                let component: Vec<_> = ids
                    .iter()
                    .filter_map(|id| pending.remove(id).cloned())
                    .collect();
                if component.len() != ids.len() {
                    return Err(graph_error("recovery graph edge has no member"));
                }
                let manifest_id = format!("{capture_id}/{first}");
                let members = component
                    .iter()
                    .map(|r| {
                        let row = store
                            .with_database(|db| db.resume_intent(&r.run_id.to_string()))
                            .map_err(graph_error)?
                            .ok_or_else(|| graph_error("missing recovery intent"))?;
                        let intent = ResumeIntent::decode(row).map_err(graph_error)?;
                        if r.version != 1
                            || intent.run_id != r.run_id
                            || intent.incarnation != r.old_incarnation
                            || intent.parent_run_id != r.parent
                            || intent.role != r.role
                        {
                            return Err(graph_error("recovery member identity mismatch"));
                        }
                        Ok(RecoveryMemberRecord {
                            run_id: r.run_id.to_string(),
                            incarnation: r.old_incarnation.clone(),
                            intent_revision: r.intent_revision,
                            snapshot: snapshot_receipt(&intent),
                            resume: intent.active
                                && intent.stop_reason.is_none()
                                && !intent.replay_secret_detected,
                            record_json: serde_json::to_string(r).map_err(graph_error)?,
                        })
                    })
                    .collect::<Result<Vec<_>, RuntimeError>>()?;
                let record = RecoveryManifestRecord {
                    manifest_id: manifest_id.clone(),
                    schema_version: 2,
                    committed: false,
                    superseded: false,
                    edges: edges(&component),
                    members,
                };
                if let Some((id, revision)) = restart.as_mut() {
                    let tx = store
                        .handle
                        .mutate_restart(
                            (*id).into(),
                            Some(**revision),
                            storage::recovery::restart::RestartMutation::SaveComponent(record),
                        )
                        .map_err(graph_error)?;
                    **revision = tx.revision;
                } else {
                    store
                        .handle
                        .prepare_recovery_manifest(record)
                        .map_err(graph_error)?;
                    store
                        .handle
                        .commit_recovery_manifest(manifest_id.clone())
                        .map_err(graph_error)?;
                }
                Ok(manifest_id)
            })();
            match saved {
                Ok(id) => manifests.push(id),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(manifests)
    }
    /// Read-only: candidates still require CURRENT authority. No automatic
    /// registration, provider call, claim consumption or activation occurs.
    ///
    /// A manifest's component does not depend on other manifests' candidate
    /// results. Checks over a whole restart transaction belong to the adoption
    /// proof (`require_recovery_manifest`) and run here and in
    /// `recovery_plan_component` alike. A candidate condition added here that
    /// spans groups must also be added there.
    pub fn recovery_plan(&self) -> Result<RecoveryPlan, RuntimeError> {
        let store = self.planning_store()?;
        let mut plan = RecoveryPlan::default();
        let mut covered = BTreeSet::new();
        let loads = store
            .with_database(|db| db.recovery_manifests())
            .map_err(graph_error)?;
        let claims = store
            .with_database(|db| db.recovery_claim_loads())
            .map_err(graph_error)?;
        for load in loads {
            let component_runs = planned_runs(store, &load.manifest_id)?;
            if !load.record.as_ref().is_ok_and(|m| m.superseded) {
                covered.extend(component_runs.iter().copied());
            }
            self.plan_manifest(store, load, component_runs, &claims, &mut plan);
        }
        // Legacy/crash intents without a committed manifest are never candidates.
        // Every stored row is still decoded (a corrupt row must be reported even when a
        // manifest covers it), but only its outcome is kept: each payload is dropped as soon
        // as it has been judged.
        store
            .with_database(|db| {
                db.for_each_recovery_intent(|(id, row)| {
                    let run = id.and_then(|id| id.parse::<RunId>().ok());
                    match row.ok().and_then(|row| ResumeIntent::decode(row).ok()) {
                        Some(intent) if intent.active && !covered.contains(&intent.run_id) => {
                            plan.report.skipped.push(RecoveryOutcome {
                                manifest_id: None,
                                runs: vec![intent.run_id],
                                reason: RecoveryReason::NoCommittedManifest,
                            })
                        }
                        None => plan.report.blocked.push(RecoveryOutcome {
                            manifest_id: None,
                            runs: run.into_iter().collect(),
                            reason: RecoveryReason::CorruptComponent,
                        }),
                        _ => {}
                    }
                })
            })
            .map_err(graph_error)?;
        Ok(plan)
    }
    /// The component `recovery_plan()` would list for this manifest, through the
    /// same per-manifest check. It does not depend on other manifests' candidate
    /// results, but keeps the whole-transaction checks the manifest's adoption
    /// proof requires (`require_recovery_manifest`: planned capture digest /
    /// adopted clean stop). It reports nothing: intents without a committed
    /// manifest are only reported by `recovery_plan()`.
    pub fn recovery_plan_component(
        &self,
        manifest_id: &str,
    ) -> Result<Option<RecoveryComponent>, RuntimeError> {
        let store = self.planning_store()?;
        let load = store
            .with_database(|db| db.recovery_manifest(manifest_id))
            .map_err(graph_error)?;
        let claims = store
            .with_database(|db| db.recovery_claim_loads())
            .map_err(graph_error)?;
        let component_runs = planned_runs(store, manifest_id)?;
        let mut plan = RecoveryPlan::default();
        self.plan_manifest(store, load, component_runs, &claims, &mut plan);
        Ok(plan.components.pop())
    }
    fn planning_store(&self) -> Result<&crate::RunStore, RuntimeError> {
        if !self.shared.dispatch_tails.capture_valid() {
            return Err(graph_error("capture invalidated by terminal handoff"));
        }
        self.shared
            .run_store
            .get()
            .ok_or_else(|| graph_error("no run store"))
    }
    /// Judges one manifest of a plan and appends what it finds to `plan`.
    fn plan_manifest(
        &self,
        store: &crate::RunStore,
        load: RecoveryLoad,
        component_runs: Vec<RunId>,
        claims: &[RecoveryClaimLoad],
        plan: &mut RecoveryPlan,
    ) {
        let id = load.manifest_id;
        let mut candidates = Vec::new();
        let mut required = vec![RequiredRecoveryAuthority::CurrentConfiguration];
        let check = (|| -> Result<(), RecoveryReason> {
            let manifest = load.record.map_err(|problem| {
                if problem == storage::recovery::RecoveryProblem::UnsupportedFormat {
                    RecoveryReason::UnknownSchema
                } else {
                    RecoveryReason::CorruptComponent
                }
            })?;
            if manifest.superseded {
                return Err(RecoveryReason::SupersededManifest);
            }
            if !manifest.committed {
                return Err(RecoveryReason::PartialManifest);
            }
            if manifest.schema_version != 2 {
                return Err(RecoveryReason::UnknownSchema);
            }
            let records = manifest
                .members
                .iter()
                .map(|m| {
                    serde_json::from_str::<RunRecoveryRecord>(&m.record_json)
                        .map_err(|_| RecoveryReason::CorruptComponent)
                })
                .collect::<Result<Vec<_>, _>>()?;
            if edges(&records) != manifest.edges {
                return Err(RecoveryReason::MissingEdge);
            }
            // A durable paused Stop increments the old revision. Identity and
            // explicit Stop win over that expected conflict or PendingClaim.
            for member in manifest.members.iter().filter(|m| m.resume) {
                let intent = store
                    .with_database(|db| db.resume_intent(&member.run_id))
                    .map_err(|_| RecoveryReason::CorruptComponent)?
                    .ok_or(RecoveryReason::CorruptComponent)?;
                let intent =
                    ResumeIntent::decode(intent).map_err(|_| RecoveryReason::CorruptComponent)?;
                if intent.incarnation == member.incarnation {
                    match intent.stop_reason {
                        Some(StopReason::OperatorStopped) => {
                            return Err(RecoveryReason::OperatorStopped);
                        }
                        Some(StopReason::Cancelled) => return Err(RecoveryReason::Cancelled),
                        Some(StopReason::CliDisconnected) => {
                            return Err(RecoveryReason::CliDisconnected);
                        }
                        _ => {}
                    }
                    if !intent.active {
                        return Err(RecoveryReason::Terminal);
                    }
                }
            }
            for (_, claim) in claims.iter().filter(|(manifest, _)| manifest == &id) {
                let claim = claim
                    .as_ref()
                    .map_err(|_| RecoveryReason::CorruptComponent)?;
                if !matches!(claim.state, RecoveryClaimState::Released { .. }) {
                    return Err(RecoveryReason::PendingClaim);
                }
            }
            for (member, r) in manifest.members.iter().zip(&records) {
                if r.version != 1
                    || member.run_id != r.run_id.to_string()
                    || member.incarnation != r.old_incarnation
                    || member.intent_revision != r.intent_revision
                {
                    return Err(RecoveryReason::CorruptComponent);
                }
                let (row, revision, snapshot) = store
                    .with_database(|db| {
                        Ok((
                            db.resume_intent(&member.run_id)?,
                            db.resume_intent_revision(&member.run_id)?,
                            db.run_context(&member.run_id)?,
                        ))
                    })
                    .map_err(|_| RecoveryReason::CorruptComponent)?;
                let intent = ResumeIntent::decode(row.ok_or(RecoveryReason::CorruptComponent)?)
                    .map_err(|_| RecoveryReason::CorruptComponent)?;
                if revision != Some(member.intent_revision)
                    || intent.incarnation != member.incarnation
                {
                    return Err(RecoveryReason::IntentRevisionConflict);
                }
                if !intent.active || intent.stop_reason.is_some() {
                    let reason = match intent.stop_reason {
                        Some(StopReason::OperatorStopped) => RecoveryReason::OperatorStopped,
                        Some(StopReason::Cancelled) => RecoveryReason::Cancelled,
                        Some(StopReason::CliDisconnected) => RecoveryReason::CliDisconnected,
                        _ => RecoveryReason::Terminal,
                    };
                    plan.report.skipped.push(RecoveryOutcome {
                        manifest_id: Some(id.clone()),
                        runs: vec![r.run_id],
                        reason,
                    });
                    continue;
                }
                if !member.resume {
                    return Err(RecoveryReason::CorruptComponent);
                }
                if intent.parent_run_id != r.parent || intent.role != r.role {
                    return Err(RecoveryReason::CorruptComponent);
                }
                if !intent.tool_intent.is_empty() {
                    return Err(RecoveryReason::UnconfirmedEffects);
                }
                if intent.checkpoint.as_ref().is_some_and(|c| {
                    c.boundary == crate::checkpoint::CheckpointBoundary::ToolsWaiting
                }) != !r.waits.is_empty()
                {
                    return Err(RecoveryReason::UnfinishedWaitUnsupportedIn06a);
                }
                if !r.waits.is_empty() && snapshot.is_none() {
                    return Err(RecoveryReason::UnfinishedWaitUnsupportedIn06a);
                }
                if let Some(receipt) = &member.snapshot {
                    let snapshot = snapshot.ok_or(RecoveryReason::MissingSnapshot)?;
                    if crate::restore::validate_recovery_waits(&snapshot, &r.waits).is_err() {
                        return Err(RecoveryReason::UnfinishedWaitUnsupportedIn06a);
                    }
                    if !receipt.matches(&snapshot) {
                        return Err(RecoveryReason::MissingSnapshot);
                    }
                    let d: crate::restore::RunRestoreDescriptor =
                        serde_json::from_str(&snapshot.config_json)
                            .map_err(|_| RecoveryReason::CorruptComponent)?;
                    if d.non_restorable_reason.as_deref() == Some("snapshot_consumed") {
                        return Err(RecoveryReason::SnapshotConsumed);
                    }
                } else if intent.initial_input.is_none() {
                    return Err(RecoveryReason::MissingSnapshot);
                }
                let root = records
                    .iter()
                    .find(|root| root.run_id == r.root && root.parent.is_none())
                    .ok_or(RecoveryReason::MissingEdge)?;
                if r.recipe.policy != root.recipe.policy {
                    return Err(RecoveryReason::CorruptComponent);
                }
                match &root.recipe.policy {
                    ResumePolicy::CoreOwned | ResumePolicy::CoreOwnedArchivedWaiting { .. } => {}
                    ResumePolicy::CliInvocation { .. } => {
                        required.push(RequiredRecoveryAuthority::CliContinuity);
                        return Err(RecoveryReason::CliContinuityRequired);
                    }
                    ResumePolicy::Unsupported => return Err(RecoveryReason::UnknownOwnership),
                }
                if r.recipe.settings_reference != crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE {
                    return Err(RecoveryReason::CurrentSettingsRequired);
                }
                candidates.push(r.run_id);
            }
            Ok(())
        })();
        match check {
            Ok(()) => {
                if !candidates.is_empty()
                    && !store
                        .with_database(|db| db.restart_for_manifest(&id))
                        .is_ok_and(|tx| tx.is_none())
                    && self.require_recovery_manifest(&id).is_err()
                {
                    plan.report.blocked.push(RecoveryOutcome {
                        manifest_id: Some(id),
                        runs: component_runs,
                        reason: RecoveryReason::PlannedAdoptionRequired,
                    });
                } else if !candidates.is_empty() {
                    plan.components.push(RecoveryComponent {
                        manifest_id: id,
                        runs: candidates,
                        required_authority: required,
                    });
                }
            }
            Err(reason)
                if matches!(
                    reason,
                    RecoveryReason::SupersededManifest
                        | RecoveryReason::IntentRevisionConflict
                        | RecoveryReason::OperatorStopped
                        | RecoveryReason::Cancelled
                        | RecoveryReason::CliDisconnected
                        | RecoveryReason::Terminal
                ) =>
            {
                plan.report.skipped.push(RecoveryOutcome {
                    manifest_id: Some(id),
                    runs: component_runs,
                    reason,
                });
            }
            Err(reason) => plan.report.blocked.push(RecoveryOutcome {
                manifest_id: Some(id),
                runs: component_runs,
                reason,
            }),
        }
    }
}
