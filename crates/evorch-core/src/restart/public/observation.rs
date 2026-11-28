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
                if i == 0 {
                    self.check_known_ledgers(expected).await?;
                }
            }
            let observation = runtime.observe_restart_recipes();
            let observed = match self.recipes.collect().await {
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
                return Err(refused("recipe members or ownership changed"));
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
        if let Some(expected) = expected {
            self.check_known_ledgers(expected).await?;
        }
        Err(refused("normal progress exhausted the observation budget"))
    }

    // Recipe collection requires a settled runtime inventory. A real archive
    // change must remain diagnosable even when snapshots never settle.
    async fn check_known_ledgers(&self, expected: &RecipeProof) -> Result<(), AdminFailure> {
        if expected.ledgers.is_empty() {
            return Ok(());
        }
        let actual = self.recipes.read_ledgers(expected.ledgers.clone()).await?;
        self.compare_current_ledgers(&expected.ledgers, &actual)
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
            if self.canonical(&state, binding)?.is_some() {
                return Ok(());
            }
            let position = state
                .prepared
                .iter()
                .position(|p| p.binding == *binding)
                .ok_or_else(|| refused("inspection proof missing or expired"))?;
            state.prepared.remove(position).unwrap()
        };
        if !prepared.proof.bindings.is_current() {
            return Err(binding_changed());
        }
        match self
            .core
            .0
            .runtime
            .validate_restart_preflight(&prepared.proof.preflight, &prepared.proof.recipes)
        {
            Ok(()) => {}
            Err(runtime::RuntimeError::RestartObservationChanged) => {
                prepared.proof = self.observe_preflight(Some(&prepared.proof)).await?;
            }
            Err(error) => return Err(preflight_error(error)),
        }
        for n in 0..ADMISSION_OBSERVATIONS {
            match self
                .recipes
                .verify_ledgers(prepared.proof.ledgers.clone())
                .await
            {
                Ok(LedgerVerification::Current(fence)) => {
                    prepared.ledger_fence = fence;
                    break;
                }
                Ok(LedgerVerification::Changed(actual)) => {
                    self.compare_current_ledgers(&prepared.proof.ledgers, &actual)?;
                    return Err(ledger_changed());
                }
                Err(e) if ordinary_recipe_progress(&e) => {
                    if n + 1 == ADMISSION_OBSERVATIONS {
                        return Err(refused("ledger observation did not settle"));
                    }
                    prepared.proof = self.observe_preflight(Some(&prepared.proof)).await?;
                }
                Err(e) => return Err(e),
            }
        }
        let mut state = self.state.lock().unwrap();
        if state.prepared.len() == 32 {
            state.prepared.pop_front();
        }
        state.prepared.push_back(prepared);
        Ok(())
    }

    fn compare_current_ledgers(
        &self,
        expected: &RecipeLedgers,
        actual: &RecipeLedgers,
    ) -> Result<(), AdminFailure> {
        if expected != actual {
            let members = self
                .core
                .0
                .runtime
                .restart_recipe_diagnostic_members()
                .unwrap_or_default();
            if let Some(cause) = archived_child_for_ledger_change(expected, actual, &members) {
                return Err(refused(&cause.archived_child_message()));
            }
        }
        compare_ledgers(expected, actual)
    }
}

pub(super) fn refused(reason: &str) -> AdminFailure {
    error(ErrorCode::Conflict, &format!("restart refused: {reason}"))
}

pub(super) fn binding_changed() -> AdminFailure {
    refused("current chat, goal, project or lane authority changed")
}

pub(crate) fn ledger_changed() -> AdminFailure {
    workbench_protocol::errors::WorkbenchError::new(
        ErrorCode::Conflict,
        "restart ledger observation changed; inspect again",
        RetryAdvice::AfterResync,
    )
}

/// Root/thread identities are retained in the compared values, independent
/// of the SQLite writer's process-local observation stamp.
pub(crate) fn first_changed_ledger<'a>(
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

pub(crate) fn compare_ledgers(
    expected: &RecipeLedgers,
    actual: &RecipeLedgers,
) -> Result<(), AdminFailure> {
    if let Some((thread, run)) = first_changed_ledger(expected, actual) {
        let thread: String = thread
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        let subject = run.map_or_else(|| thread.clone(), |run| format!("{thread}/{run}"));
        return Err(refused(&format!(
            "lane generation or thread/archive ledger changed: {subject}"
        )));
    }
    Ok(())
}

pub(crate) fn archived_child_for_ledger_change(
    expected: &RecipeLedgers,
    actual: &RecipeLedgers,
    members: &[runtime::RestartRecipeDiagnosticMember],
) -> Option<crate::restart::PreparationCause> {
    crate::restart::PreparationCause::archived_child(members.iter().cloned(), |thread| {
        actual.get(thread) != expected.get(thread)
            && actual.get(thread).is_some_and(|l| l.archive.is_archived())
    })
}

pub(crate) fn ordinary_recipe_progress(error: &AdminFailure) -> bool {
    error.code == ErrorCode::Conflict && error.retry == RetryAdvice::AfterResync
}

pub(super) fn preflight_error(failure: runtime::RuntimeError) -> AdminFailure {
    use runtime::RuntimeError::*;
    match failure {
        RestartRunUnavailable { .. } => {
            error(ErrorCode::UnsupportedCapability, &failure.to_string())
        }
        RestartAuthorityChanged { .. } => refused(&failure.to_string()),
        RestartObservationChanged => {
            refused("observation changed at the commit boundary; inspect again")
        }
        RestartBusy => refused("lifecycle admission is no longer open"),
        _ => error(
            ErrorCode::StorageUnavailable,
            "restart storage preflight failed",
        ),
    }
}
