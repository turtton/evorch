use super::*;

const ADMISSION_OBSERVATIONS: usize = 5;

pub(super) struct RecipeProof {
    pub(super) recipes: Recipes,
    pub(super) preflight: Arc<runtime::RestartPreflight>,
    pub(super) ledgers: RecipeLedgers,
    pub(super) bindings: workbench_host::lane::BindingObservation,
}

pub(crate) struct RecipeSourceProof {
    pub source: Arc<dyn RecipeSource>,
    pub bindings: workbench_host::lane::BindingObservation,
    pub ledgers: RecipeLedgers,
    pub preflight: Arc<runtime::RestartPreflight>,
}

impl PublicRestartCoordinator {
    pub(super) async fn observe_preflight(
        &self,
        expected: Option<&RecipeProof>,
    ) -> Result<RecipeProof, AdminFailure> {
        let runtime = &self.core.0.runtime;
        let baseline = runtime.observe_restart_recipes();
        let mut binding = expected.map(|p| p.bindings.clone());
        let mut ledgers = expected.map(|p| p.ledgers.clone());
        for i in 0..ADMISSION_OBSERVATIONS {
            if binding.as_ref().is_some_and(|p| !p.is_current()) {
                return Err(binding_changed());
            }
            runtime
                .check_restart_recipe_authority(&baseline)
                .map_err(preflight_error)?;
            if let Some(expected) = expected {
                runtime
                    .check_restart_preflight_authority(&expected.preflight)
                    .map_err(preflight_error)?;
            }
            if i != 0 || expected.is_some() {
                self.check_ledger_refusal(ledgers.as_ref()).await?;
            }
            let observation = runtime.observe_restart_recipes();
            let collected = if expected.is_none() {
                self.recipes.collect_for_admission().await
            } else {
                self.recipes.collect().await
            };
            let observed = match collected {
                Ok(observed) => observed,
                Err(error) if ordinary_recipe_progress(&error) => continue,
                Err(error) => return Err(error),
            };
            if !observed.bindings.is_current()
                || binding
                    .as_ref()
                    .is_some_and(|p| !p.same_revision(&observed.bindings))
            {
                return Err(binding_changed());
            }
            if let Some(expected) = &ledgers {
                self.compare_current_ledgers(expected, &observed.ledgers)?;
            }
            if expected.is_some_and(|p| {
                !crate::restart::preparing::same_members(&p.recipes, &observed.recipes)
            }) {
                return Err(refused(
                    RestartRefusalReason::AuthorityChanged,
                    "recipe members or ownership changed",
                ));
            }
            binding.get_or_insert_with(|| observed.bindings.clone());
            ledgers.get_or_insert_with(|| observed.ledgers.clone());
            let runtime_for_db = runtime.clone();
            let recipes = observed.recipes;
            let (recipes, preflight) = tokio::task::spawn_blocking(move || {
                let preflight =
                    runtime_for_db.prepare_restart_quiesce_observed(&recipes, observation);
                (recipes, preflight)
            })
            .await
            .map_err(|_| failed())?;
            if !observed.bindings.is_current() {
                return Err(binding_changed());
            }
            runtime
                .check_restart_recipe_authority(&baseline)
                .map_err(preflight_error)?;
            if let Some(expected) = expected {
                runtime
                    .check_restart_preflight_authority(&expected.preflight)
                    .map_err(preflight_error)?;
            }
            match preflight {
                Ok(preflight) => {
                    return Ok(RecipeProof {
                        recipes,
                        preflight: Arc::new(preflight),
                        bindings: observed.bindings,
                        ledgers: observed.ledgers,
                    });
                }
                Err(runtime::RuntimeError::RestartObservationChanged) => continue,
                Err(error) => return Err(preflight_error(error)),
            }
        }
        self.check_ledger_refusal(ledgers.as_ref()).await?;
        Err(refused(
            RestartRefusalReason::ObservationChanged,
            "normal progress exhausted the observation budget",
        ))
    }

    async fn check_ledger_refusal(
        &self,
        known: Option<&RecipeLedgers>,
    ) -> Result<(), AdminFailure> {
        match read_ledger_refusal(&self.core.0.runtime, &*self.recipes, known).await? {
            Some(refusal) => Err(refusal.failure),
            None => Ok(()),
        }
    }

    pub(super) async fn refresh_prepared(
        &self,
        binding: &RestartBinding,
    ) -> Result<(), AdminFailure> {
        // Re-read the configured allowlist outside all transition locks. A
        // changed target is a refusal, never a reason to probe a replacement.
        self.targets.targets(self.epoch).await?;
        self.check_request(binding)?;
        let mut prepared = {
            let mut state = self.state.lock().unwrap();
            if self.canonical(&state, binding)?.is_some()
                || self.resolving(&state, binding, None)?.is_some()
            {
                return Ok(());
            }
            let position = state
                .prepared
                .iter()
                .position(|p| p.binding == *binding)
                .ok_or_else(|| {
                    refused(
                        RestartRefusalReason::ProofExpired,
                        "inspection proof missing or expired",
                    )
                })?;
            state.prepared.remove(position).unwrap()
        };
        self.refresh_proof(&mut prepared.proof, &mut prepared.ledger_fence)
            .await?;
        let mut state = self.state.lock().unwrap();
        if state.prepared.len() == 32 {
            state.prepared.pop_front();
        }
        state.prepared.push_back(prepared);
        Ok(())
    }

    pub(super) async fn refresh_proof(
        &self,
        proof: &mut RecipeProof,
        ledger_fence: &mut Option<storage::ThreadLedgerObservation>,
    ) -> Result<(), AdminFailure> {
        if !proof.bindings.is_current() {
            return Err(binding_changed());
        }
        match self
            .core
            .0
            .runtime
            .validate_restart_preflight(&proof.preflight, &proof.recipes)
        {
            Ok(()) => {}
            Err(runtime::RuntimeError::RestartObservationChanged) => {
                *proof = self.observe_preflight(Some(proof)).await?;
            }
            Err(error) => return Err(preflight_error(error)),
        }
        for n in 0..ADMISSION_OBSERVATIONS {
            match self.recipes.verify_ledgers(proof.ledgers.clone()).await {
                Ok(LedgerVerification::Current(fence)) => {
                    *ledger_fence = fence;
                    break;
                }
                Ok(LedgerVerification::Changed(actual)) => {
                    self.compare_current_ledgers(&proof.ledgers, &actual)?;
                    return Err(ledger_changed());
                }
                Err(e) if ordinary_recipe_progress(&e) => {
                    if n + 1 == ADMISSION_OBSERVATIONS {
                        self.check_ledger_refusal(Some(&proof.ledgers)).await?;
                        return Err(refused(
                            RestartRefusalReason::ObservationChanged,
                            "ledger observation did not settle",
                        ));
                    }
                    *proof = self.observe_preflight(Some(proof)).await?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn compare_current_ledgers(
        &self,
        expected: &RecipeLedgers,
        actual: &RecipeLedgers,
    ) -> Result<(), AdminFailure> {
        if let Some(refusal) = ledger_refusal(&self.core.0.runtime, Some(expected), actual) {
            return Err(refusal.failure);
        }
        Ok(())
    }
}

/// A refusal. `reason` is what clients branch on; `text` is for people and logs
/// and never carries more than the classification and opaque identifiers.
pub(super) fn refused(reason: RestartRefusalReason, text: &str) -> AdminFailure {
    classified(
        error(ErrorCode::Conflict, &format!("restart refused: {text}")),
        reason,
    )
}

pub(crate) fn classified(failure: AdminFailure, reason: RestartRefusalReason) -> AdminFailure {
    failure.with_details(ErrorDetails::RestartRefusal { reason })
}

pub(super) fn binding_changed() -> AdminFailure {
    refused(
        RestartRefusalReason::AuthorityChanged,
        "current chat, goal, project or lane authority changed",
    )
}

pub(crate) fn ledger_changed() -> AdminFailure {
    classified(
        workbench_protocol::errors::WorkbenchError::new(
            ErrorCode::Conflict,
            "restart ledger observation changed; inspect again",
            RetryAdvice::AfterResync,
        ),
        RestartRefusalReason::ObservationChanged,
    )
}

/// Root/thread identities are retained in the compared values, independent
/// of the SQLite writer's process-local observation stamp.
fn first_changed_ledger<'a>(
    expected: &'a RecipeLedgers,
    actual: &'a RecipeLedgers,
) -> Option<(&'a str, Option<runtime::RunId>)> {
    expected
        .iter()
        .chain(actual.iter())
        .find_map(|(thread, ledger)| {
            let old = expected.get(thread);
            let new = actual.get(thread);
            (old != new).then(|| {
                let root = old.or(new).unwrap_or(ledger);
                let id = root
                    .thread
                    .as_ref()
                    .and_then(|r| r.root.as_deref())
                    .or_else(|| root.lane.as_ref().map(|l| l.1.as_str()))
                    .and_then(|id| id.parse().ok())
                    .or(root.inspected_root);
                (thread.as_str(), id)
            })
        })
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn compare_ledgers(
    expected: &RecipeLedgers,
    actual: &RecipeLedgers,
) -> Result<(), AdminFailure> {
    if let Some((thread, run)) = first_changed_ledger(expected, actual) {
        return Err(ledger_change_error(thread, run));
    }
    Ok(())
}

fn ledger_change_error(thread: &str, run: Option<RunId>) -> AdminFailure {
    let thread: String = thread
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let subject = run.map_or_else(|| thread.clone(), |run| format!("{thread}/{run}"));
    refused(
        RestartRefusalReason::ObservationChanged,
        &format!("lane generation or thread/archive ledger changed: {subject}"),
    )
}

pub(crate) struct LedgerRefusal {
    pub(crate) failure: AdminFailure,
    pub(crate) cause: Option<crate::restart::PreparationCause>,
}

pub(crate) fn ledger_keys(expected: &RecipeLedgers) -> RecipeLedgerKeys {
    expected
        .iter()
        .map(|(thread, ledger)| (thread.clone(), ledger.inspected_root))
        .collect()
}

/// Without a prior observation, only check threads with an unfinished child;
/// there are no prior values against which to claim a semantic change.
/// Neither those identities nor the returned ledger values are proof to admit.
pub(crate) async fn read_ledger_refusal(
    runtime: &runtime::AgentRuntime,
    source: &dyn RecipeSource,
    expected: Option<&RecipeLedgers>,
) -> Result<Option<LedgerRefusal>, AdminFailure> {
    let keys = match expected {
        Some(expected) => ledger_keys(expected),
        None => runtime
            .restart_recipe_diagnostic_members()
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.active && !m.lane && m.parent.is_some())
            .filter_map(|m| m.thread.map(|thread| (thread, None)))
            .collect(),
    };
    if keys.is_empty() {
        return Ok(None);
    }
    let actual = source.read_ledgers(keys).await?;
    Ok(ledger_refusal(runtime, expected, &actual))
}

pub(crate) fn ledger_refusal(
    runtime: &runtime::AgentRuntime,
    expected: Option<&RecipeLedgers>,
    actual: &RecipeLedgers,
) -> Option<LedgerRefusal> {
    use crate::restart::{PreparationCause, PreparationCauseReason};
    if expected == Some(actual) {
        return None;
    }
    let members = runtime
        .restart_recipe_diagnostic_members()
        .unwrap_or_default();
    if let Some(cause) = PreparationCause::archived_child(members.iter().cloned(), |thread| {
        actual.get(thread).is_some_and(|l| l.archive.is_archived())
            && expected.is_none_or(|expected| actual.get(thread) != expected.get(thread))
    }) {
        return Some(LedgerRefusal {
            failure: refused(
                RestartRefusalReason::ArchivedChildWithoutAuthority,
                &cause.archived_child_message(),
            ),
            cause: Some(cause),
        });
    }
    let expected = expected?;
    let (thread, root) = first_changed_ledger(expected, actual)?;
    let root = root.or_else(|| {
        members.iter().find_map(|m| {
            (m.parent.is_none() && m.thread.as_deref() == Some(thread)).then_some(m.run)
        })
    });
    Some(LedgerRefusal {
        failure: ledger_change_error(thread, root),
        cause: root.map(|root| {
            PreparationCause::new(
                root,
                Some(thread),
                Some(PreparationCauseReason::ThreadLedgerChanged),
            )
        }),
    })
}

pub(crate) fn ordinary_recipe_progress(error: &AdminFailure) -> bool {
    error.code == ErrorCode::Conflict && error.retry == RetryAdvice::AfterResync
}

pub(super) fn preflight_error(failure: runtime::RuntimeError) -> AdminFailure {
    use runtime::RuntimeError::*;
    match failure {
        // The run's own reason is runtime text and never reaches the wire.
        RestartRunUnavailable { run_id, .. } => classified(
            error(
                ErrorCode::UnsupportedCapability,
                &format!("restart unsupported: {run_id} cannot supply safe restart evidence"),
            ),
            RestartRefusalReason::RunUnavailable,
        ),
        RestartAuthorityChanged { .. } => {
            refused(RestartRefusalReason::AuthorityChanged, &failure.to_string())
        }
        RestartObservationChanged => refused(
            RestartRefusalReason::ObservationChanged,
            "observation changed at the commit boundary; inspect again",
        ),
        RestartBusy => refused(
            RestartRefusalReason::AdmissionClosed,
            "lifecycle admission is no longer open",
        ),
        _ => classified(
            error(
                ErrorCode::StorageUnavailable,
                "restart storage preflight failed",
            ),
            RestartRefusalReason::StorageUnavailable,
        ),
    }
}
