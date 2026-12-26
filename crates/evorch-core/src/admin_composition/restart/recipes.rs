//! Current recipe evidence. Only initial admission can publish a missing
//! binding, from current sidebar authority, never from a saved recipe.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use crate::restart::public::{LedgerVerification, RecipeLedgerKeys, RecipeSource, ledger_keys};
use crate::restart::public::{
    ObservedRecipes, RecipeLedgers, RecipeThreadLedger, RecipeThreadState, Recipes,
};
use crate::restart::{PreparationCause, PreparationCauseReason};
use runtime::{
    AgentRuntime, RestartRecipeMember, RunId,
    quiesce::{CORE_RECOVERY_SETTINGS_REFERENCE, RecoveryRecipe, ResumePolicy},
    restore::RunRestoreDescriptor,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use workbench_host::admin::{AdminIo, AdminReader};
use workbench_host::{
    admin::AdminFailure,
    areas::workspace::{SidebarArchiveReader, SidebarThreadArchive},
    bootstrap::BootstrappedHost,
    commands::RootRecoveryActivity,
    ingress::CommandHost,
    lane::BindingObservation,
};
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};

/// Reads only this host's current conversation bindings and capture inventory.
pub struct HostRecipeSource {
    runtime: AgentRuntime,
    host: Arc<Mutex<CommandHost>>,
    storage: storage::StorageConfig,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    reader: Arc<AdminReader>,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    writer: storage::StorageHandle,
    archive: Option<SidebarArchiveReader>,
}
struct Bindings {
    observed: BindingObservation,
    recovery: RootRecoveryActivity,
    chats: BTreeMap<String, RunId>,
    goals: BTreeMap<String, RunId>,
    projects: BTreeMap<String, String>,
    ledgers: RecipeLedgers,
}
impl HostRecipeSource {
    pub(crate) async fn collect_clean_stop(&self) -> Result<Recipes, String> {
        let mut bindings = self.bindings().map_err(|e| e.to_string())?;
        let members = self
            .runtime
            .restart_recipe_inventory()
            .map_err(|e| e.to_string())?;
        let checked = members.clone();
        let storage = self.storage.clone();
        let archive = self.archive.clone();
        // The sole clean-stop owner runs this after reaping; the public
        // admin reader is already closed to new jobs.
        let recipes = tokio::task::spawn_blocking(move || {
            let db = open_database(&storage)?;
            let archives = observe_archives(&db, archive.as_ref())?;
            let mut roots = BTreeMap::<RunId, Vec<RestartRecipeMember>>::new();
            for member in checked {
                roots.entry(member.root).or_default().push(member);
            }
            let mut recipes = Recipes::new();
            for members in roots.into_values() {
                if members.iter().all(|m| m.replay_secret_detected) {
                    continue;
                }
                let Some(root) = members.iter().find(|m| m.parent.is_none()) else {
                    return Err(unavailable());
                };
                let Some(thread) = root.thread.as_deref() else {
                    continue;
                };
                if !root.conversation
                    || bindings.goals.contains_key(thread)
                    || bindings.projects.contains_key(thread)
                    || members
                        .iter()
                        .any(|m| !m.replay_secret_detected && (m.goal || m.internal))
                {
                    continue;
                }
                let lane = db
                    .lane_by_thread(thread)
                    .map_err(|_| unavailable_for(root.run))?;
                if check_lane(root, lane.as_ref()).is_err() {
                    continue;
                }
                let ledger = read_ledger(&db, thread, lane.as_ref(), &archives, Some(root.root))?;
                if ledger.archive == SidebarThreadArchive::Unresolved {
                    continue;
                }
                if !root.lane {
                    let current = bindings.chats.get(thread);
                    let aliased = bindings
                        .chats
                        .iter()
                        .any(|(key, run)| run == &root.run && key != thread);
                    let archive_valid = root.waiting
                        && root.active
                        && !members
                            .iter()
                            .any(|m| m.parent.is_some() && m.active && !m.replay_secret_detected)
                        && ledger.thread.as_ref().is_some_and(|row| {
                            !row.superseded && row.root.as_deref() == Some(&root.run.to_string())
                        });
                    if aliased
                        || if ledger.archive.is_archived() {
                            !archive_valid || current.is_some_and(|id| id != &root.run)
                        } else {
                            current != Some(&root.run)
                        }
                    {
                        continue;
                    }
                }
                bindings.ledgers.insert(thread.to_owned(), ledger);
                match read_recipes(&storage, &bindings, &members, archive.as_ref()) {
                    Ok(Ok(observed)) => recipes.extend(observed.recipes),
                    Err(failure) if failure.code == ErrorCode::UnsupportedCapability => {
                        continue;
                    }
                    Err(failure) | Ok(Err((failure, _))) => return Err(failure),
                }
            }
            if !bindings.observed.is_current() || bindings.recovery.in_flight() {
                return Err(binding_changed());
            }
            Ok(recipes)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        // An unsupported root is omitted from recipe authority, not from the
        // runtime's graph. Cross-root deliveries still join its whole cohort.
        self.check_inventory(&members).map_err(|e| e.to_string())?;
        Ok(recipes)
    }

    pub fn new(host: &BootstrappedHost) -> Self {
        Self {
            runtime: host.runtime.clone(),
            host: host.host.clone(),
            storage: host.storage_config().clone(),
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            reader: host.admin.reader().clone(),
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            writer: host.storage_writer().clone(),
            archive: host
                .host
                .lock()
                .ok()
                .and_then(|h| h.sidebar_archive_reader()),
        }
    }
    fn bindings(&self) -> Result<Bindings, AdminFailure> {
        let host = self.host.lock().map_err(|_| unavailable())?;
        let service = host.service();
        let recovery = service.observe_root_recovery();
        if recovery.in_flight() {
            return Err(conflict());
        }
        let observed = service.lane_bindings().observe();
        // Only memory copies under CommandHost; all storage I/O is outside.
        Ok(Bindings {
            observed,
            recovery,
            chats: service.bindings.chat_runs.clone(),
            goals: service.bindings.goal_runs.clone(),
            projects: service.bindings.goal_projects.clone(),
            ledgers: BTreeMap::new(),
        })
    }
    fn check_inventory(&self, expected: &[RestartRecipeMember]) -> Result<(), AdminFailure> {
        let current = self
            .runtime
            .restart_recipe_inventory()
            .map_err(|error| match error {
                runtime::RuntimeError::RestartRunUnavailable { run_id, .. } => conflict_for(run_id),
                _ => conflict(),
            })?;
        inventory_unchanged(expected, &current)
    }
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    async fn collect_current(
        &self,
        cause: &mut Option<PreparationCause>,
    ) -> Result<ObservedRecipes, AdminFailure> {
        let bindings = self.bindings()?;
        let recovery = bindings.recovery.clone();
        let initial = self
            .runtime
            .restart_recipe_inventory()
            .map_err(inventory_error)?;
        // Lanes need not have a GUI/chat binding. Validate the canonical
        // root/generation ledger outside CommandHost.
        let storage = self.storage.clone();
        let archive = self.archive.clone();
        let checked = initial.clone();
        let bindings = self
            .reader
            .read(move || {
                let mut bindings = bindings;
                let db = open_database(&storage)?;
                let archives = observe_archives(&db, archive.as_ref())?;
                // A revoked root needs no recipe, but its real root ledger is
                // still required if a healthy descendant will resume.
                let roots = checked
                    .iter()
                    .filter(|m| !m.replay_secret_detected)
                    .map(|m| m.root)
                    .collect::<std::collections::BTreeSet<_>>();
                for member in checked
                    .iter()
                    .filter(|m| m.parent.is_none() && roots.contains(&m.run))
                {
                    let thread = member
                        .thread
                        .as_deref()
                        .ok_or_else(|| unsupported(member.run, "unbound root"))?;
                    let lane = db
                        .lane_by_thread(thread)
                        .map_err(|_| unavailable_for(member.run))?;
                    if !member.replay_secret_detected {
                        check_lane(member, lane.as_ref())?;
                    }
                    bindings.ledgers.insert(
                        thread.to_owned(),
                        read_ledger(&db, thread, lane.as_ref(), &archives, Some(member.root))?,
                    );
                }
                Ok(bindings)
            })
            .await;
        let bindings = match bindings {
            Ok(bindings) => bindings,
            Err(failure) => {
                self.check_inventory(&initial)?;
                return Err(failure);
            }
        };
        let members = self
            .runtime
            .restart_recipe_inventory()
            .map_err(inventory_error)?;
        inventory_unchanged(&initial, &members)?;
        if !bindings.observed.is_current() {
            return Err(binding_changed());
        }
        // A captured parent must not accidentally grant its children fresh
        // authority. Check children first so an archived root cannot mask the
        // actual blocker with the generic missing-binding failure.
        if let Some(child) = PreparationCause::archived_child(
            members
                .iter()
                .filter(|m| !m.replay_secret_detected)
                .map(Into::into),
            |thread| {
                bindings
                    .ledgers
                    .get(thread)
                    .is_some_and(|l| l.archive.is_archived())
            },
        ) {
            let failure = archived_child_without_authority(&child);
            *cause = Some(child);
            return Err(failure);
        }
        let waiting_roots = members
            .iter()
            .filter(|m| m.parent.is_none() && m.active && m.waiting && m.conversation && !m.lane)
            .map(|m| m.run)
            .collect::<std::collections::BTreeSet<_>>();
        for member in members.iter().filter(|m| !m.replay_secret_detected) {
            if member.goal {
                return Err(unsupported(member.run, "goal"));
            }
            if member.internal {
                return Err(unsupported(member.run, "internal run"));
            }
            if member.setup
                && (member.parent.is_some()
                    || member.role != "Worker"
                    || member.lane
                    || !member.conversation)
            {
                return Err(unsupported(member.run, "setup root identity changed"));
            }
            let thread = member
                .thread
                .as_ref()
                .ok_or_else(|| unsupported(member.run, "unbound root"))?;
            if bindings
                .ledgers
                .get(thread)
                .is_some_and(|l| l.archive == SidebarThreadArchive::Unresolved)
            {
                *cause = Some(PreparationCause::new(
                    member.root,
                    Some(thread),
                    Some(PreparationCauseReason::ThreadLedgerChanged),
                ));
                return Err(unsupported(member.root, "unresolved thread family"));
            }
            if bindings.goals.contains_key(thread)
                || (!member.lane && bindings.projects.contains_key(thread))
                || bindings
                    .goals
                    .values()
                    .any(|run| *run == member.root || *run == member.run)
            {
                return Err(unsupported(member.run, "goal"));
            }
            if !member.lane {
                let ledger = &bindings.ledgers[thread];
                let current = bindings.chats.get(thread);
                let aliased = bindings
                    .chats
                    .iter()
                    .any(|(key, run)| run == &member.root && key != thread);
                if ledger.archive.is_archived() {
                    if !waiting_roots.contains(&member.root)
                        || ledger.thread.as_ref().is_none_or(|row| {
                            row.superseded || row.root.as_deref() != Some(&member.root.to_string())
                        })
                        || current.is_some_and(|run| run != &member.root)
                        || aliased
                    {
                        return Err(unsupported(
                            member.run,
                            "archive is not a current Waiting conversation",
                        ));
                    }
                } else if current != Some(&member.root) || aliased {
                    return Err(unsupported(member.run, "unconfirmed current root binding"));
                }
            }
            if member.parent.is_none() && !member.conversation {
                return Err(unsupported(member.run, "non-conversation root"));
            }
        }
        let storage = self.storage.clone();
        let checked = members.clone();
        let archive = self.archive.clone();
        let recipes = self
            .reader
            .read(move || read_recipes(&storage, &bindings, &checked, archive.as_ref()))
            .await;
        let recipes = match recipes {
            Ok(Ok(recipes)) => recipes,
            Ok(Err((failure, diagnostic))) => {
                *cause = Some(diagnostic);
                return Err(failure);
            }
            // A run that finished a turn between the inventory and the read has a
            // newer snapshot than the one the inventory carries. That is a change
            // of the observation (observe again), not an unsupported run: only an
            // inventory that is still the same keeps the refusal.
            Err(failure) => {
                self.check_inventory(&members)?;
                return Err(failure);
            }
        };
        // Evidence, not an admission reservation. Public preflight independently
        // binds this inventory to its opaque runtime observation.
        self.check_inventory(&members)?;
        if recovery.in_flight() {
            return Err(conflict());
        }
        if !recipes.bindings.is_current() {
            return Err(binding_changed());
        }
        Ok(recipes)
    }
}
/// The public restart's source (Linux only until ADR 0054 plan step 5).
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
impl RecipeSource for HostRecipeSource {
    fn collect(&self) -> AdminIo<'_, ObservedRecipes> {
        Box::pin(async { self.collect_current(&mut None).await })
    }

    fn collect_for_admission(&self) -> AdminIo<'_, ObservedRecipes> {
        Box::pin(async {
            use workbench_host::areas::workspace::{
                RetainedBindingError, repair_initial_retained_binding,
            };
            let runtime = self.runtime.clone();
            let host = self.host.clone();
            self.reader.read(move || {
                for member in runtime.restart_recipe_inventory().map_err(inventory_error)? {
                    if !member.replay_secret_detected && member.parent.is_none() && member.active && member.waiting && !member.lane
                        && let Some(thread) = member.thread.as_deref()
                    {
                        repair_initial_retained_binding(&host, thread).map_err(|error| match error {
                            RetainedBindingError::Progress => conflict_for(member.run),
                            RetainedBindingError::Storage(reason) => {
                                tracing::warn!(run = %member.run, %reason, "retained binding observation failed");
                                unavailable_for(member.run)
                            }
                            RetainedBindingError::Archived | RetainedBindingError::AuthorityChanged =>
                                unsupported(member.run, "retained Waiting binding authority changed"),
                        })?;
                    }
                }
                Ok(())
            }).await?;
            self.collect_current(&mut None).await
        })
    }

    fn collect_for_preparation<'a>(
        &'a self,
        cause: &'a mut Option<PreparationCause>,
    ) -> AdminIo<'a, ObservedRecipes> {
        Box::pin(self.collect_current(cause))
    }

    fn verify_ledgers(&self, expected: RecipeLedgers) -> AdminIo<'_, LedgerVerification> {
        Box::pin(async move {
            if expected.is_empty() {
                return Ok(LedgerVerification::Current(None));
            }
            let changed = crate::restart::public::ledger_changed;
            let observed = self.writer.observe_thread_ledger();
            let actual = self.read_ledgers(ledger_keys(&expected)).await?;
            if actual != expected {
                return Ok(LedgerVerification::Changed(actual));
            }
            observed
                .filter(|stamp| stamp.is_current())
                .map(|stamp| LedgerVerification::Current(Some(stamp)))
                .ok_or_else(changed)
        })
    }

    fn read_ledgers(&self, keys: RecipeLedgerKeys) -> AdminIo<'_, RecipeLedgers> {
        Box::pin(async move {
            if keys.is_empty() {
                return Ok(RecipeLedgers::new());
            }
            let storage = self.storage.clone();
            let archive = self.archive.clone();
            self.reader
                .read(move || {
                    let db = open_database(&storage)?;
                    let archives = observe_archives(&db, archive.as_ref())?;
                    keys.into_iter()
                        .map(|(thread, inspected_root)| {
                            let lane = db.lane_by_thread(&thread).map_err(|_| unavailable())?;
                            let ledger = read_ledger(
                                &db,
                                &thread,
                                lane.as_ref(),
                                &archives,
                                inspected_root,
                            )?;
                            Ok((thread, ledger))
                        })
                        .collect()
                })
                .await
        })
    }
}
fn inventory_unchanged(
    expected: &[RestartRecipeMember],
    current: &[RestartRecipeMember],
) -> Result<(), AdminFailure> {
    let common = expected.len().min(current.len());
    if let Some(member) = expected.get(common).or_else(|| current.get(common)) {
        return Err(member_changed(member.run));
    }
    for (before, after) in expected.iter().zip(current) {
        if before != after {
            let mut prior = before.clone();
            prior.snapshots.clone_from(&after.snapshots);
            prior
                .context_fingerprint
                .clone_from(&after.context_fingerprint);
            prior.waiting = after.waiting;
            return Err(if prior == *after {
                conflict_for(before.run)
            } else {
                member_changed(before.run)
            });
        }
    }
    Ok(())
}
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
fn inventory_error(error: runtime::RuntimeError) -> AdminFailure {
    match error {
        runtime::RuntimeError::RestartObservationChanged => conflict(),
        runtime::RuntimeError::RestartRunUnavailable { run_id, reason } => {
            unsupported(run_id, &reason)
        }
        _ => unavailable(),
    }
}
fn open_database(storage: &storage::StorageConfig) -> Result<storage::Database, AdminFailure> {
    if !storage.db_path.is_file() {
        return Err(unavailable());
    }
    storage::Database::open_read_only(&storage.db_path).map_err(|_| unavailable())
}
fn check_lane(
    member: &RestartRecipeMember,
    lane: Option<&storage::lanes::LaneRecord>,
) -> Result<(), AdminFailure> {
    if member.lane != lane.is_some() {
        return Err(unsupported(member.run, "lane scope mismatch"));
    }
    if let Some(lane) = lane
        && (lane.thread_id != member.thread.as_deref().unwrap_or_default()
            || lane.root_run_id.as_deref() != Some(member.root.to_string().as_str())
            || (member.parent.is_none()
                && (member.role != runtime::Role::Orchestrator.name() || !member.conversation)))
    {
        return Err(unsupported(member.run, "lane ledger mismatch"));
    }
    Ok(())
}
fn unavailable_for(run: RunId) -> AdminFailure {
    unsupported(run, "source unavailable")
}
type RecipeRead = Result<ObservedRecipes, (AdminFailure, PreparationCause)>;

fn read_recipes(
    storage: &storage::StorageConfig,
    bindings: &Bindings,
    members: &[RestartRecipeMember],
    archive: Option<&SidebarArchiveReader>,
) -> Result<RecipeRead, AdminFailure> {
    // Do not create an empty DB and mistake a missing source for no runs.
    let db = open_database(storage)?;
    let archives = observe_archives(&db, archive)?;
    let mut recipes = Recipes::new();
    let terminal_roots = members
        .iter()
        .filter(|m| m.parent.is_none() && m.replay_secret_detected)
        .map(|m| m.run)
        .collect::<std::collections::BTreeSet<_>>();
    for member in members.iter().filter(|m| !m.replay_secret_detected) {
        let thread = member
            .thread
            .as_deref()
            .ok_or_else(|| unsupported(member.run, "unbound root"))?;
        let lane = db
            .lane_by_thread(thread)
            .map_err(|_| unavailable_for(member.run))?;
        let expected = bindings.ledgers.get(thread).ok_or_else(binding_changed)?;
        let actual = read_ledger(&db, thread, lane.as_ref(), &archives, Some(member.root))?;
        if let Err(failure) = check_ledger(thread, Some(member.root), expected, &actual) {
            if let Some(child) = PreparationCause::archived_child(
                members
                    .iter()
                    .filter(|m| !m.replay_secret_detected)
                    .map(Into::into),
                |t| t == thread && actual.archive.is_archived(),
            ) {
                return Ok(Err((archived_child_without_authority(&child), child)));
            }
            let diagnostic = PreparationCause::new(
                member.root,
                Some(thread),
                Some(PreparationCauseReason::ThreadLedgerChanged),
            );
            return Ok(Err((failure, diagnostic)));
        }
        check_lane(member, lane.as_ref())?;
        let record = db
            .run_context(&member.run.to_string())
            .map_err(|_| unavailable_for(member.run))?
            .ok_or_else(|| unsupported(member.run, "missing snapshot"))?;
        let descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json)
            .map_err(|_| unsupported(member.run, "corrupt descriptor"))?;
        if descriptor.lane_scope.is_some() != member.lane {
            return Err(unsupported(member.run, "lane"));
        }
        if descriptor.durable_task_id.is_some() {
            return Err(unsupported(member.run, "task-associated run"));
        }
        if descriptor.parent_run_id != member.parent
            || descriptor.thread_id.as_deref() != Some(thread)
            || descriptor.role != member.role
            || descriptor.setup_binding.is_some() != member.setup
            || record.role != member.role
            || record.parent_run_id != member.parent.map(|run| run.to_string())
        {
            return Err(unsupported(member.run, "descriptor mismatch"));
        }
        let context_fingerprint = storage::recovery::restart::restart_digest(&(
            &descriptor.project_root,
            &descriptor.model_preference,
            descriptor.interactive,
            descriptor.keep_alive,
        ))
        .map_err(|_| unsupported(member.run, "descriptor mismatch"))?;
        if context_fingerprint != member.context_fingerprint {
            return Err(unsupported(member.run, "descriptor mismatch"));
        }
        let references: Vec<_> = member
            .snapshots
            .iter()
            .filter(|reference| {
                matches!(
                    reference,
                    runtime::checkpoint::SnapshotReference::RunContext { .. }
                )
            })
            .collect();
        if references.is_empty()
            || references
                .iter()
                .any(|reference| !reference.available(Some(&record)))
        {
            return Err(unsupported(member.run, "missing or changed snapshot"));
        }
        let policy = if !member.lane && actual.archive.is_archived() {
            let Some(identity) = db
                .archived_waiting_thread(thread, &member.root.to_string())
                .map_err(|_| unavailable_for(member.run))?
            else {
                return Err(unsupported(member.run, "missing archive Waiting identity"));
            };
            if !actual.archive.matches_waiting_thread(&identity, true)
                || descriptor.project_root.as_deref()
                    != Some(std::path::Path::new(&identity.project_root))
                || (member.active && (!member.waiting || member.parent.is_some()))
                || (!member.active
                    && !matches!(record.terminal_phase.as_str(), "Done" | "Error" | "Stopped"))
            {
                return Err(unsupported(
                    member.run,
                    "archive Waiting snapshot or authority mismatch",
                ));
            }
            ResumePolicy::CoreOwnedArchivedWaiting { thread: identity }
        } else {
            ResumePolicy::CoreOwned
        };
        let recipe = RecoveryRecipe {
            settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy,
            goal_id: None,
            lane: descriptor.lane_scope,
            descriptor: Some(descriptor),
        };
        if terminal_roots.contains(&member.root) {
            // Recovery binds a whole graph to the root policy. Copy the
            // healthy member's checked policy for the graph endpoint only;
            // the revoked root has no resume descriptor or replay authority.
            recipes
                .entry(member.root)
                .or_insert_with(|| RecoveryRecipe {
                    descriptor: None,
                    ..recipe.clone()
                });
        }
        recipes.insert(member.run, recipe);
    }
    if !bindings.observed.is_current() {
        return Err(binding_changed());
    }
    Ok(Ok(ObservedRecipes {
        recipes,
        bindings: bindings.observed.clone(),
        ledgers: bindings.ledgers.clone(),
    }))
}
fn read_ledger(
    db: &storage::Database,
    thread: &str,
    lane: Option<&storage::lanes::LaneRecord>,
    archives: &BTreeMap<String, SidebarThreadArchive>,
    inspected_root: Option<RunId>,
) -> Result<RecipeThreadLedger, AdminFailure> {
    let archive = archives
        .get(thread)
        .cloned()
        .unwrap_or(SidebarThreadArchive::Missing);
    // Once a sidebar registration exists, compare its project authority, not
    // whether the asynchronous projection has caught up to it.
    let database_owns_project = archive == SidebarThreadArchive::Missing;
    let thread = db
        .thread(thread)
        .map_err(|_| unavailable())?
        .map(|row| RecipeThreadState {
            root: row.root_run_id,
            project_id: row.project_id.filter(|_| database_owns_project),
            project_root: row.project_root.filter(|_| database_owns_project),
            superseded: row.superseded,
        });
    let lane = lane.map(|row| {
        (
            row.lane_id.clone(),
            row.root_run_id.clone().unwrap_or_default(),
            row.generation,
            row.management_revision,
        )
    });
    Ok(RecipeThreadLedger {
        inspected_root,
        thread,
        lane,
        archive,
    })
}

fn observe_archives(
    db: &storage::Database,
    archive: Option<&SidebarArchiveReader>,
) -> Result<BTreeMap<String, SidebarThreadArchive>, AdminFailure> {
    archive
        .ok_or_else(unavailable)?
        .observe(db)
        .map_err(|_| unavailable())
}
fn check_ledger(
    thread: &str,
    run: Option<RunId>,
    expected: &RecipeThreadLedger,
    actual: &RecipeThreadLedger,
) -> Result<(), AdminFailure> {
    let reason = if expected.lane != actual.lane {
        "lane identity, management revision or generation changed"
    } else if expected.thread != actual.thread || expected.archive != actual.archive {
        "thread root, project or archive ledger changed"
    } else {
        return Ok(());
    };
    let thread: String = thread
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let subject = run.map(|run| format!("{thread}/{run}")).unwrap_or(thread);
    Err(WorkbenchError::new(
        ErrorCode::Conflict,
        format!("restart refused: {reason}: {subject}"),
        RetryAdvice::Never,
    ))
}
fn binding_changed() -> AdminFailure {
    WorkbenchError::new(
        ErrorCode::Conflict,
        "restart chat, goal or project binding changed",
        RetryAdvice::Never,
    )
}
fn member_changed(run: RunId) -> AdminFailure {
    WorkbenchError::new(
        ErrorCode::Conflict,
        format!("restart authority or membership changed: {run}"),
        RetryAdvice::Never,
    )
}
fn conflict_for(run: RunId) -> AdminFailure {
    WorkbenchError::new(
        ErrorCode::Conflict,
        format!("restart recipe inventory changed: {run}; inspect again"),
        RetryAdvice::AfterResync,
    )
}
fn archived_child_without_authority(cause: &PreparationCause) -> AdminFailure {
    WorkbenchError::new(
        ErrorCode::UnsupportedCapability,
        format!("restart refused: {}", cause.archived_child_message()),
        RetryAdvice::Never,
    )
}
fn unsupported(run: RunId, kind: &str) -> AdminFailure {
    WorkbenchError::new(
        ErrorCode::UnsupportedCapability,
        format!(
            "restart unsupported: {run}: {kind}; finish the affected run normally before retrying"
        ),
        RetryAdvice::Never,
    )
}
fn unavailable() -> AdminFailure {
    WorkbenchError::new(
        ErrorCode::Busy,
        "restart recipe source unavailable",
        RetryAdvice::Never,
    )
}
fn conflict() -> AdminFailure {
    WorkbenchError::new(
        ErrorCode::Conflict,
        "restart recipe inventory changed; inspect again",
        RetryAdvice::AfterResync,
    )
}

// Every recipe test admits through the public restart gate, which opens on darwin in part 3b.
#[cfg(all(test, target_os = "linux"))]
mod tests;
