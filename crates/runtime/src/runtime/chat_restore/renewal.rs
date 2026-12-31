//! Current callers may reuse stopped root history; disk delivery cannot renew authority.

use super::*;

impl AgentRuntime {
    pub(in crate::runtime) fn validate_history_restore(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        authority: &RunConfig,
    ) -> Result<(), RuntimeError> {
        self.validate_history_restore_inner(record, descriptor, authority, false)
    }

    /// A history whose Claude Agent SDK summary boundary stopped the session and was never
    /// committed is not carried to a new run ID, whatever the new run would continue on: the
    /// boundary is completed only by the run that holds its records, and a history continued
    /// elsewhere would leave them unfinished. Judged before any run is registered or any
    /// evidence is written.
    pub(in crate::runtime) fn refuse_stopped_sdk_boundary(
        &self,
        record: &storage::RunContextRecord,
        name: &str,
    ) -> Result<(), RuntimeError> {
        Self::stopped_sdk_boundary_refusal(record, name, false)
    }

    /// A new message to a run whose Claude Agent SDK summary boundary stopped the session and was
    /// never committed is refused before anything of it is saved (the history, the input receipt
    /// and the model selection): the boundary completes only from the history it stopped on, so a
    /// saved message would leave the run unable to complete it. A continuation without a message
    /// is not refused here.
    pub(in crate::runtime) fn refuse_input_over_stopped_sdk_boundary(
        record: &storage::RunContextRecord,
    ) -> Result<(), RuntimeError> {
        Self::stopped_sdk_boundary_refusal(record, &record.run_id, true)
    }

    /// [`crate::compaction::sdk_stopped::never_redone`] as the saved record says it.
    pub(in crate::runtime) fn never_redone_sdk_continuation(
        record: &storage::RunContextRecord,
        held: &crate::compaction::sdk_stopped::Record,
    ) -> Option<&'static str> {
        let compacted =
            serde_json::from_str::<Vec<crate::CompactionCheckpoint>>(&record.checkpoints_json)
                .is_ok_and(|checkpoints| !checkpoints.is_empty());
        crate::compaction::sdk_stopped::never_redone(&record.run_id, held, compacted, || {
            serde_json::from_str::<Vec<providers::Message>>(&record.messages_json)
                .is_ok_and(|messages| crate::restore::holds_no_answer(&messages))
        })
    }

    fn stopped_sdk_boundary_refusal(
        record: &storage::RunContextRecord,
        name: &str,
        new_input: bool,
    ) -> Result<(), RuntimeError> {
        use crate::compaction::sdk_stopped::{self as stopped, Class};
        let checkpoints: Vec<crate::CompactionCheckpoint> =
            serde_json::from_str(&record.checkpoints_json).map_err(|error| {
                RuntimeError::RunRestoreFailed {
                    run_id: record.run_id.clone(),
                    reason: RunRestoreFailure::CorruptContext(
                        CorruptContextError::checkpoints_json(error),
                    ),
                }
            })?;
        let held = stopped::record(&record.run_id);
        let classify = || match stopped::classify(&record.run_id, &held, |id| {
            checkpoints.iter().any(|checkpoint| checkpoint.id == id)
        }) {
            Class::Clear => None,
            Class::Recover(held) if new_input => {
                Some(stopped::input_refused_message(&record.run_id, &held))
            }
            Class::Recover(held) => Some(stopped::held_message(&record.run_id, &held)),
            Class::Stop(reason) => Some(reason),
        };
        let Some(reason) = Self::never_redone_sdk_continuation(record, &held)
            .map(str::to_owned)
            .or_else(classify)
        else {
            return Ok(());
        };
        Err(RuntimeError::RunRestoreFailed {
            run_id: name.to_owned(),
            reason: RunRestoreFailure::UnsupportedConfig(reason),
        })
    }

    pub(super) fn validate_retained_history_restore(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        authority: &RunConfig,
    ) -> Result<(), RuntimeError> {
        self.validate_history_restore_inner(record, descriptor, authority, true)
    }

    fn validate_history_restore_inner(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        authority: &RunConfig,
        retained_root: bool,
    ) -> Result<(), RuntimeError> {
        let fail = |reason: String| RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: RunRestoreFailure::UnsupportedConfig(reason),
        };
        let role = Role::from_name(&record.role).map_err(|_| fail("unknown saved role".into()))?;
        // Before any check that returns early: a GitHub marker never stands beside another
        // dedicated one.
        if descriptor.mixes_dedicated_markers() {
            return Err(fail(crate::github_intake::REFUSED.into()));
        }
        let setup = self
            .verify_setup_restore(Some(descriptor), authority, role, descriptor.parent_run_id)
            .map_err(|_| fail(crate::setup::START_AGAIN.into()))?;
        if setup {
            self.validate_stopped_history_tree(record, "setup root", retained_root)?;
            return Ok(());
        }
        // The thread being restored into: the one this run is bound to now, else the saved
        // one. The saved marker must name it, and the current binding must too.
        let target_thread = record
            .run_id
            .parse::<crate::RunId>()
            .ok()
            .and_then(|run| self.goal_thread(run))
            .or_else(|| descriptor.thread_id.clone());
        let github = self
            .verify_github_intake_restore(
                Some(descriptor),
                authority,
                role,
                descriptor.parent_run_id,
                target_thread.as_deref(),
            )
            .map_err(|_| fail(crate::github_intake::REFUSED.into()))?;
        if github {
            self.validate_stopped_history_tree(record, "github intake root", retained_root)?;
            return Ok(());
        }
        let intake = self
            .verify_discord_intake_restore(
                Some(descriptor),
                authority,
                role,
                descriptor.parent_run_id,
                target_thread.as_deref(),
            )
            .map_err(|_| fail(crate::discord_intake::REFUSED.into()))?;
        if intake {
            self.validate_stopped_history_tree(record, "discord intake root", retained_root)?;
            return Ok(());
        }
        // Current callers reuse history, not the old execution or tool jobs.
        // Retain the authority/identity gates while reporting lost outcomes to
        // the next model turn instead of refusing the entire conversation.
        // The obsolete ownership marker permits history recovery only. Lost
        // outcomes are reported by the conversation loader, never replayed.
        let original_ownership_only = descriptor.renewable_ownership_only();
        let history_descriptor = descriptor.conversation_descriptor();
        let descriptor = &history_descriptor;
        if (record.restorable && descriptor.restorable)
            || original_ownership_only
            || descriptor.renewable_root_context()
        {
            self.validate_stopped_history_tree(record, "root", retained_root)?;
            return Ok(());
        }
        Err(fail(
            descriptor
                .non_restorable_reason
                .clone()
                .unwrap_or_else(|| "実行設定".into()),
        ))
    }

    fn validate_stopped_history_tree(
        &self,
        record: &storage::RunContextRecord,
        scope: &str,
        retained_root: bool,
    ) -> Result<(), RuntimeError> {
        let root = record.run_id.parse::<crate::RunId>().map_err(|error| {
            RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: RunRestoreFailure::CorruptContext(CorruptContextError::saved_run_id(error)),
            }
        })?;
        // Fence pending admission and registered runs together, in the same
        // lock order as spawning: admissions, then runs.
        let terminal = matches!(record.terminal_phase.as_str(), "Stopped" | "Done" | "Error");
        {
            let admissions = self
                .shared
                .admissions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let runs = lock_runs(&self.shared.runs);
            let active = runs.iter().filter_map(|(id, entry)| {
                if retained_root && id == &root && entry.archived_waiting.is_some() {
                    return None;
                }
                matches!(
                    *entry.phase_rx.borrow(),
                    AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
                )
                .then_some(*id)
            });
            let pending = admissions
                .iter()
                .filter_map(|(id, admission)| admission.snapshot().result.is_none().then_some(*id));
            for id in active.chain(pending) {
                // A terminal root can leave background descendants running.
                // Their parent links still address its stable run ID, so only
                // another incarnation of that root conflicts. Checkpoints can
                // describe interrupted execution and retain the subtree gate.
                // Runs outside this tree never block history reuse.
                let conflicts = if terminal {
                    id == root
                } else {
                    belongs_to_subtree(id, root, |candidate| {
                        runs.get(&candidate).and_then(|run| run.parent).or_else(|| {
                            admissions
                                .get(&candidate)
                                .and_then(|admission| admission.snapshot().parent)
                        })
                    })
                };
                if conflicts {
                    return Err(RuntimeError::RunRestoreFailed {
                        run_id: record.run_id.clone(),
                        reason: RunRestoreFailure::UnsupportedConfig(format!(
                            "{scope}_reconciliation_required: the previous root or a descendant is still running or awaiting admission"
                        )),
                    });
                }
            }
        }
        // Terminal cleanup can fail while retaining process handles. Reusing
        // history must not race a shell still modifying the old workspace.
        if self
            .shared
            .executor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .has_running_shell_jobs(&record.run_id)
        {
            return Err(RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: RunRestoreFailure::UnsupportedConfig(
                    "shell_cleanup_required: previous shell processes are still running".into(),
                ),
            });
        }
        Ok(())
    }
}

/// Missing ancestry and cycles cannot establish membership in the resumed tree.
fn belongs_to_subtree(
    live: RunId,
    root: RunId,
    mut parent: impl FnMut(RunId) -> Option<RunId>,
) -> bool {
    let mut cursor = Some(live);
    let mut visited = std::collections::HashSet::new();
    while let Some(candidate) = cursor {
        if candidate == root {
            return true;
        }
        if !visited.insert(candidate) {
            return false;
        }
        cursor = parent(candidate);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Model {
        admission_pending: AtomicBool,
    }

    #[async_trait::async_trait]
    impl AgentModel for Model {
        fn requires_admission(&self) -> bool {
            self.admission_pending.load(Ordering::Relaxed)
        }

        async fn admit(
            &self,
            _: &crate::AgentInvocationContext,
            _: Role,
        ) -> Result<(), RuntimeError> {
            std::future::pending().await
        }

        async fn complete(
            &self,
            _: &crate::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            Ok(providers::ChatResponse {
                usage_reported: true,
                message: providers::Message {
                    role: providers::Role::Assistant,
                    content: vec![providers::ContentBlock::Text {
                        text: "saved history".into(),
                    }],
                },
                finish_reason: providers::FinishReason::Stop,
                usage: providers::Usage::default(),
            })
        }

        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "test".into()
        }
    }

    struct Fixture {
        runtime: AgentRuntime,
        model: Arc<Model>,
        root: RunId,
        record: storage::RunContextRecord,
        _storage: storage::Storage,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        async fn new(phase: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = storage::StorageConfig {
                db_path: dir.path().join("renewal.sqlite3"),
                ..Default::default()
            };
            let storage = storage::Storage::open(config.clone()).unwrap();
            let bus = Arc::new(EventBus::new(128));
            let model = Arc::new(Model::default());
            let runtime =
                AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
                    .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
            let root = runtime.delegate_background(
                Role::Orchestrator,
                "root".into(),
                RunConfig::default(),
            );
            assert_eq!(runtime.wait(root).await.unwrap(), AgentRunPhase::Done);
            let mut record = runtime
                .shared
                .run_store
                .get()
                .unwrap()
                .restore_record(root)
                .unwrap()
                .unwrap();
            record.terminal_phase = phase.into();
            storage.handle().upsert_run_context(&record).unwrap();
            Self {
                runtime,
                model,
                root,
                record,
                _storage: storage,
                _dir: dir,
            }
        }

        fn spawn(&self, parent: Option<RunId>) -> RunId {
            self.runtime
                .spawn_reserved(
                    self.runtime.reserve_run_id(),
                    parent,
                    Role::Worker,
                    "child",
                    RunConfig::default(),
                )
                .unwrap()
        }

        fn validate(&self) -> Result<(), RuntimeError> {
            self.runtime
                .validate_stopped_history_tree(&self.record, "root", false)
        }

        fn assert_reconciliation(&self) {
            assert!(
                matches!(self.validate(), Err(RuntimeError::RunRestoreFailed {
                reason: RunRestoreFailure::UnsupportedConfig(reason), ..
            }) if reason == "root_reconciliation_required: the previous root or a descendant is still running or awaiting admission")
            );
        }
    }

    #[tokio::test]
    async fn terminal_record_allows_live_direct_child() {
        for phase in ["Stopped", "Done", "Error"] {
            let fixture = Fixture::new(phase).await;
            fixture.spawn(Some(fixture.root));
            fixture.validate().unwrap();
        }
    }

    #[tokio::test]
    async fn terminal_record_allows_live_descendants_and_unrelated_runs() {
        // Given: a terminal root whose grandchild (via an unregistered
        // intermediate) and an unrelated thread's run are both still live.
        for phase in ["Stopped", "Done", "Error"] {
            let fixture = Fixture::new(phase).await;
            let child = fixture.spawn(Some(fixture.root));
            fixture.spawn(Some(child));
            let intermediate = fixture.runtime.reserve_run_id();
            fixture
                .runtime
                .seed_spawn_intent(intermediate, &fixture.root.to_string());
            fixture.spawn(Some(intermediate));
            fixture.spawn(None);
            let foreign = fixture.runtime.reserve_run_id();
            fixture.spawn(Some(foreign));
            // When/Then: resuming the conversation is not blocked by them.
            fixture.validate().unwrap();
        }
    }

    #[tokio::test]
    async fn every_record_rejects_a_live_incarnation_of_its_root() {
        for saved_phase in ["Stopped", "Done", "Error", "Checkpoint"] {
            for live_phase in [
                AgentRunPhase::Pending,
                AgentRunPhase::Running,
                AgentRunPhase::Waiting,
            ] {
                let fixture = Fixture::new(saved_phase).await;
                fixture
                    .runtime
                    .entry(fixture.root)
                    .unwrap()
                    .phase_tx
                    .send_replace(live_phase);
                fixture.assert_reconciliation();
                assert_eq!(
                    fixture
                        .runtime
                        .shared
                        .run_store
                        .get()
                        .unwrap()
                        .restore_record(fixture.root)
                        .unwrap(),
                    Some(fixture.record),
                    "rejection must preserve the {saved_phase} snapshot"
                );
            }
        }
    }

    #[tokio::test]
    async fn rejected_restore_keeps_snapshot_while_its_root_awaits_admission() {
        for phase in ["Stopped", "Done", "Error", "Checkpoint"] {
            // Given: an earlier start of the root still awaits provider
            // admission under the same run ID.
            let fixture = Fixture::new(phase).await;
            fixture
                .runtime
                .entry(fixture.root)
                .unwrap()
                .phase_tx
                .send_replace(AgentRunPhase::Stopped);
            fixture
                .model
                .admission_pending
                .store(true, Ordering::Relaxed);
            fixture
                .runtime
                .spawn_reserved(
                    fixture.root,
                    None,
                    Role::Orchestrator,
                    "root",
                    RunConfig::default(),
                )
                .unwrap();
            assert!(
                fixture
                    .runtime
                    .admission_snapshot(fixture.root)
                    .unwrap()
                    .result
                    .is_none()
            );
            // When: the operator continues the same conversation again.
            let error = fixture
                .runtime
                .continue_goal(fixture.root, "continue".into(), RunConfig::default())
                .unwrap_err();
            // Then: the second start is refused without consuming the snapshot.
            assert!(
                matches!(&error, RuntimeError::RunRestoreFailed {
                reason: RunRestoreFailure::UnsupportedConfig(reason), ..
            } if reason.starts_with("root_reconciliation_required")),
                "{error}"
            );
            assert_eq!(
                fixture
                    .runtime
                    .shared
                    .run_store
                    .get()
                    .unwrap()
                    .restore_record(fixture.root)
                    .unwrap(),
                Some(fixture.record)
            );
        }
    }

    #[tokio::test]
    async fn checkpoint_still_rejects_live_descendants_without_consuming_snapshot() {
        for grandchild in [false, true] {
            let fixture = Fixture::new("Checkpoint").await;
            let mut parent = fixture.root;
            if grandchild {
                parent = fixture.spawn(Some(fixture.root));
                fixture
                    .runtime
                    .entry(parent)
                    .unwrap()
                    .phase_tx
                    .send_replace(AgentRunPhase::Done);
            }
            fixture.spawn(Some(parent));
            fixture.assert_reconciliation();
            assert!(
                fixture
                    .runtime
                    .continue_goal(fixture.root, "continue".into(), RunConfig::default())
                    .is_err()
            );
            assert_eq!(
                fixture
                    .runtime
                    .shared
                    .run_store
                    .get()
                    .unwrap()
                    .restore_record(fixture.root)
                    .unwrap(),
                Some(fixture.record)
            );
        }
    }

    #[tokio::test]
    async fn terminal_record_allows_admission_pending_child_but_checkpoint_does_not() {
        for phase in ["Stopped", "Done", "Error", "Checkpoint"] {
            let fixture = Fixture::new(phase).await;
            fixture
                .model
                .admission_pending
                .store(true, Ordering::Relaxed);
            let child = fixture.spawn(Some(fixture.root));
            assert!(!lock_runs(&fixture.runtime.shared.runs).contains_key(&child));
            assert!(
                fixture
                    .runtime
                    .admission_snapshot(child)
                    .unwrap()
                    .result
                    .is_none()
            );
            if phase == "Checkpoint" {
                fixture.assert_reconciliation();
            } else {
                fixture.validate().unwrap();
            }
        }
    }

    #[tokio::test]
    async fn non_stopped_record_keeps_foreign_run_behavior() {
        let fixture = Fixture::new("Done").await;
        fixture.spawn(None);
        fixture.validate().unwrap();
    }

    #[tokio::test]
    async fn terminal_goal_restores_in_place_with_live_child_and_current_authority() {
        for phase in ["Stopped", "Done", "Error"] {
            let fixture = Fixture::new(phase).await;
            fixture
                .runtime
                .entry(fixture.root)
                .unwrap()
                .phase_tx
                .send_replace(AgentRunPhase::Stopped);
            let child = fixture.spawn(Some(fixture.root));
            assert_eq!(
                fixture
                    .runtime
                    .continue_goal(fixture.root, "continue".into(), RunConfig::default(),)
                    .unwrap(),
                fixture.root
            );
            let entry = fixture.runtime.entry(fixture.root).unwrap();
            assert_eq!(*entry.phase_rx.borrow(), AgentRunPhase::Pending);
            drop(entry);
            assert_eq!(
                fixture.runtime.entry(child).unwrap().parent,
                Some(fixture.root)
            );
            let record = fixture
                .runtime
                .shared
                .run_store
                .get()
                .unwrap()
                .restore_record(fixture.root)
                .unwrap()
                .unwrap();
            let descriptor: RunRestoreDescriptor =
                serde_json::from_str(&record.config_json).unwrap();
            assert!(!record.restorable && !descriptor.restorable);
            assert_eq!(
                descriptor.non_restorable_reason.as_deref(),
                Some("snapshot_consumed")
            );
        }
    }

    #[tokio::test]
    async fn operator_self_stop_then_continue_preserves_waiting_child() {
        let fixture = Fixture::new("Done").await;
        let root = fixture.runtime.delegate_background(
            Role::Orchestrator,
            "root".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        );
        let child = fixture
            .runtime
            .spawn_reserved(
                fixture.runtime.reserve_run_id(),
                Some(root),
                Role::Worker,
                "child",
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        for run in [root, child] {
            let mut phase = fixture.runtime.entry(run).unwrap().phase_rx.clone();
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while *phase.borrow_and_update() != AgentRunPhase::Waiting {
                    phase.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
        }
        fixture
            .runtime
            .stop(root, crate::StopScope::SelfOnly)
            .unwrap();
        assert_eq!(
            fixture.runtime.wait(root).await.unwrap(),
            AgentRunPhase::Stopped
        );
        let store = fixture.runtime.shared.run_store.get().unwrap();
        assert_eq!(
            store.restore_record(root).unwrap().unwrap().terminal_phase,
            "Stopped"
        );
        assert_eq!(
            *fixture.runtime.entry(child).unwrap().phase_rx.borrow(),
            AgentRunPhase::Waiting
        );
        assert_eq!(
            fixture
                .runtime
                .continue_goal(root, "continue".into(), RunConfig::default())
                .unwrap(),
            root
        );
        assert_eq!(
            *fixture.runtime.entry(root).unwrap().phase_rx.borrow(),
            AgentRunPhase::Pending
        );
        assert_eq!(
            *fixture.runtime.entry(child).unwrap().phase_rx.borrow(),
            AgentRunPhase::Waiting
        );
        assert!(!store.restore_record(root).unwrap().unwrap().restorable);
    }

    #[tokio::test]
    async fn stopped_goal_resumes_while_an_unrelated_thread_is_running() {
        // Given: another thread's root is still running.
        let fixture = Fixture::new("Stopped").await;
        fixture
            .runtime
            .entry(fixture.root)
            .unwrap()
            .phase_tx
            .send_replace(AgentRunPhase::Stopped);
        let unrelated = fixture.spawn(None);
        // When: the operator continues the stopped conversation.
        let resumed = fixture
            .runtime
            .continue_goal(fixture.root, "continue".into(), RunConfig::default())
            .unwrap();
        // Then: it resumes in place and the unrelated run is left alone.
        assert_eq!(resumed, fixture.root);
        assert_eq!(
            *fixture
                .runtime
                .entry(fixture.root)
                .unwrap()
                .phase_rx
                .borrow(),
            AgentRunPhase::Pending
        );
        assert_eq!(
            fixture.runtime.entry(unrelated).unwrap().parent,
            None,
            "the unrelated run is not adopted into the resumed tree"
        );
    }

    #[test]
    fn subtree_membership_rejects_missing_ancestry_and_cycles() {
        let root = RunId::new(1);
        let child = RunId::new(2);
        assert!(belongs_to_subtree(root, root, |_| None));
        assert!(!belongs_to_subtree(child, root, |_| None));
        assert!(!belongs_to_subtree(child, root, |_| Some(child)));
    }
}
