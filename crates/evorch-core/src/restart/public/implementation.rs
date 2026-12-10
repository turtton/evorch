//! Public adapter over the sole #710 lifecycle owner. Installation/capability is 5a-V's job.
//! Lock order: public state -> owned-graph admission guard -> core coordinator.
#[path = "local.rs"]
mod local;
#[path = "observation.rs"]
mod observation;
#[path = "pending.rs"]
mod pending;
#[path = "resolver.rs"]
mod resolver;
#[path = "shell.rs"]
mod shell;
#[path = "update.rs"]
mod update;
use super::{RestartCoordinator, RestartId};
use crate::restart::{
    PreparationFailure, PreparationPolicy, PreparationStage, resolution::ResolutionLease,
};
use core_launcher::handoff::{
    CurrentElf,
    targets::{CaptureCheckedTarget, RestartTarget},
};
use local::TargetPlan;
pub use local::{LocalTargets, Requirements};
#[cfg(test)]
pub(crate) use observation::compare_ledgers;
use observation::*;
pub(crate) use observation::{
    RecipeSourceProof, ledger_changed, ledger_keys, ledger_refusal, ordinary_recipe_progress,
    read_ledger_refusal,
};
use pending::{PendingResolution, ResolutionStart};
use runtime::{RunId, quiesce::RecoveryRecipe};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};
pub use update::UpdateService;
use workbench_host::admin::*;
use workbench_protocol::namespaces::lifecycle::restart::RestartRequest;
use workbench_protocol::{
    errors::{ErrorCode, ErrorDetails, RetryAdvice, WorkbenchError},
    namespaces::lifecycle::{
        AdminId, AdminOutcome, LifecycleCommand, LifecycleQuery, LifecycleReply,
        restart::{
            CancelRestart, InterruptBinding, RestartBinding, RestartCommand,
            RestartManagementStatus, RestartQuery, RestartRefusalReason, RestartReply,
            RestartResolution, RestartTarget as RestartTargetView, RestartTargets,
        },
    },
    wire::{InstanceEpoch, Revision},
};

const CHILD_REAP_REFUSAL: &str =
    "owned child reap unconfirmed; retrying restart cannot clear this record";

pub type Recipes = BTreeMap<RunId, RecoveryRecipe>;
/// Recipes and the binding generation inspected by their source. No always-valid default.
pub struct ObservedRecipes {
    pub recipes: Recipes,
    pub bindings: workbench_host::lane::BindingObservation,
    pub ledgers: RecipeLedgers,
}
/// Relational identities, not last-update timestamps or mutable display data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecipeThreadLedger {
    pub inspected_root: Option<RunId>,
    pub lane: Option<(String, String, u64, u64)>,
    pub thread: Option<RecipeThreadState>,
    pub archive: workbench_host::areas::workspace::SidebarThreadArchive,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecipeThreadState {
    pub root: Option<String>,
    pub project_id: Option<String>,
    pub project_root: Option<String>,
    pub superseded: bool,
}
pub type RecipeLedgers = BTreeMap<String, RecipeThreadLedger>;
pub type RecipeLedgerKeys = BTreeMap<String, Option<RunId>>;
#[derive(Debug)]
pub enum LedgerVerification {
    Current(Option<storage::ThreadLedgerObservation>),
    Changed(RecipeLedgers),
}
/// The integration supplies CURRENT recipes without changing CLI ownership policy.
/// Runtime preflight remains authoritative; this port cannot grant execution authority.
pub trait RecipeSource: Send + Sync + 'static {
    fn collect(&self) -> AdminIo<'_, ObservedRecipes>;
    /// Only a new inspection may repair a missing retained binding.
    fn collect_for_admission(&self) -> AdminIo<'_, ObservedRecipes> {
        self.collect()
    }
    fn collect_for_preparation<'a>(
        &'a self,
        _cause: &'a mut Option<crate::restart::PreparationCause>,
    ) -> AdminIo<'a, ObservedRecipes> {
        self.collect()
    }
    fn verify_ledgers(&self, expected: RecipeLedgers) -> AdminIo<'_, LedgerVerification>;

    /// Read current values, including the archive authority, for these
    /// threads. No stamp: callers use this to detect a refusal, not to admit.
    fn read_ledgers(&self, keys: RecipeLedgerKeys) -> AdminIo<'_, RecipeLedgers> {
        Box::pin(async move {
            if keys.is_empty() {
                Ok(RecipeLedgers::new())
            } else {
                Err(error(
                    ErrorCode::StorageUnavailable,
                    "restart ledger reader unavailable",
                ))
            }
        })
    }
}
/// Hold the live Q2 collector's revision/empty-set lock through the supplied memory-only
/// transition. A read followed by an unlocked comparison is NOT an implementation.
/// No default/empty collector exists: unavailable Q2 wiring must fail closed.
pub trait UndisposedAdmission: Send + Sync + 'static {
    fn admit(
        &self,
        revision: Revision,
        transition: &mut dyn FnMut() -> Result<RestartId, AdminFailure>,
    ) -> Result<RestartId, AdminFailure>;
}
/// Adapter over the SAME host collector as the Q2 aggregate. No storage access.
pub struct LiveUndisposedAdmission {
    pub collector: Arc<workbench_host::bootstrap::recovery_disposal::LiveGraphCollector>,
    pub core: RestartCoordinator,
    pub epoch: InstanceEpoch,
}
impl UndisposedAdmission for LiveUndisposedAdmission {
    fn admit(
        &self,
        revision: Revision,
        transition: &mut dyn FnMut() -> Result<RestartId, AdminFailure>,
    ) -> Result<RestartId, AdminFailure> {
        self.collector
            .admit(self.epoch, revision, transition, |id| {
                let id = *id;
                let core = Arc::downgrade(&self.core.0);
                Arc::new(move || {
                    core.upgrade().is_some_and(|core| {
                        // Canonical reopened() clears id but retains generation.
                        // Comparing the old id to snapshot.id would never release.
                        core.owner == id.owner
                            && core.state.lock().is_ok_and(|state| {
                                state.generation == id.generation
                                    && state.id.is_none()
                                    && state.phase == super::RestartPhase::Running
                            })
                    })
                })
            })
    }
}
/// V owns BootstrappedHost, transaction creation and the exec environment. This port
/// must create/read back a Preparing tx and invoke the existing start_finalization;
/// never implement another capture boundary or restart clock. It receives only #710's
/// capture-checked target. A failed/unknown result must not retry the effect.
pub trait FinalizationOwner: Send + Sync + 'static {
    fn finalize(
        &self,
        coordinator: RestartCoordinator,
        id: RestartId,
        current: Arc<CurrentElf>,
        target: CaptureCheckedTarget,
    ) -> AdminContinuation;
}
struct AdmissionConditions<'a> {
    binding: &'a RestartBinding,
    policy: PreparationPolicy,
    undisposed: Revision,
    reservation: Option<&'a ResolutionLease>,
}
struct Prepared {
    binding: RestartBinding,
    plan: TargetPlan,
    proof: RecipeProof,
    ledger_fence: Option<storage::ThreadLedgerObservation>,
}
#[derive(Clone)]
struct Active {
    binding: RestartBinding,
    id: RestartId,
}
enum DiagnosticJoin<'a> {
    Attempt(RestartId),
    Resolution(&'a AdminId),
}
#[derive(Default)]
struct PublicState {
    // At most the common continuation capacity. Superseded inspections may conflict,
    // but can never execute a different plan or exhaust an unbounded registry.
    prepared: VecDeque<Prepared>,
    active: Option<Active>,
    resolving: Option<PendingResolution>,
    cancelled: Option<CancelRestart>,
}
/// Does not register/advertise SafeRestart. Common AdminService owns authorization,
/// accepted/started auditing, operation readback and detached continuations.
#[derive(Clone)]
pub struct PublicRestartCoordinator {
    core: RestartCoordinator,
    epoch: InstanceEpoch,
    targets: Arc<LocalTargets>,
    recipes: Arc<dyn RecipeSource>,
    graphs: Arc<dyn UndisposedAdmission>,
    finalization: Arc<dyn FinalizationOwner>,
    state: Arc<Mutex<PublicState>>,
}
impl PublicRestartCoordinator {
    pub fn new(
        core: RestartCoordinator,
        epoch: InstanceEpoch,
        targets: Arc<LocalTargets>,
        recipes: Arc<dyn RecipeSource>,
        graphs: Arc<dyn UndisposedAdmission>,
        finalization: Arc<dyn FinalizationOwner>,
    ) -> Self {
        Self {
            core,
            epoch,
            targets,
            recipes,
            graphs,
            finalization,
            state: Arc::default(),
        }
    }

    fn status_view(
        &self,
        connection: &VerifiedConnection,
        operation: Option<&AdminId>,
    ) -> Result<AdminView, AdminFailure> {
        if !connection.matches(connection.epoch()) {
            return Err(conflict());
        }
        let snapshot = self.core.snapshot_for(operation);
        Ok(LifecycleReply::Restart(RestartReply::Status(Box::new(
            RestartManagementStatus {
                audit: Default::default(),
                core_epoch: self.epoch,
                status: snapshot.to_dto(),
                resolving: snapshot.resolving,
                refusal: snapshot.refusal,
                diagnostic: snapshot
                    .diagnostic
                    .as_ref()
                    .and_then(crate::restart::AttemptDiagnostic::to_dto),
            },
        ))))
    }

    fn check_request(&self, binding: &RestartBinding) -> Result<(), AdminFailure> {
        if binding.expected_core_epoch != self.epoch {
            return Err(refused(
                RestartRefusalReason::CoreEpochChanged,
                "core epoch changed",
            ));
        }
        if !self.targets.matches(binding) {
            return Err(refused(
                RestartRefusalReason::TargetChanged,
                "target ID or catalog revision changed",
            ));
        }
        Ok(())
    }
    fn has_unconfirmed_child_reap(&self) -> bool {
        self.core
            .0
            .runtime
            .spawn_ledger()
            .is_some_and(|ledger| ledger.child_stats().unconfirmed != 0)
    }
    fn check_child_reap(&self, binding: &RestartBinding) -> Result<(), AdminFailure> {
        if !self.has_unconfirmed_child_reap() {
            return Ok(());
        }
        Err(refused(
            RestartRefusalReason::ChildReapUnconfirmed,
            &format!(
                "operation {}: {CHILD_REAP_REFUSAL}",
                binding.operation_id.as_str()
            ),
        ))
    }
    fn canonical(
        &self,
        state: &PublicState,
        binding: &RestartBinding,
    ) -> Result<Option<RestartId>, AdminFailure> {
        let snapshot = self.core.0.state.lock().unwrap();
        let Some(active) = &state.active else {
            return Ok(None);
        };
        if snapshot.id != Some(active.id) || snapshot.phase == super::RestartPhase::Running {
            return Ok(None);
        }
        // Never join an attempt this core is cancelling: refuse, do not wait.
        if snapshot.owned_cancel().is_some() {
            return Err(join_refused());
        }
        if same_conditions(&active.binding, binding) {
            Ok(Some(active.id))
        } else {
            Err(refused(
                RestartRefusalReason::ConditionsConflict,
                "an attempt with different target or interrupt conditions already owns admission",
            ))
        }
    }
    async fn inspect_request(
        &self,
        binding: &RestartBinding,
    ) -> Result<AdminInspection, AdminFailure> {
        // Strictly reload even for a new operation joining an existing request. ACK
        // resends of the same operation are handled by common readback before inspect.
        let _ = self.targets.targets(self.epoch).await?;
        self.check_request(binding)?;
        let join = {
            let state = self.state.lock().unwrap();
            let active = self.canonical(&state, binding)?;
            self.resolving(&state, binding, active)?.is_some() || active.is_some()
        };
        if join {
            return Ok(AdminInspection::Restart(binding.clone()));
        }
        if let Err(error) = self.check_child_reap(binding) {
            tracing::warn!(target: crate::logging::RESTART_DIAGNOSTIC_TARGET,
                operation = %binding.operation_id.as_str(), reason = "owned child reap unconfirmed",
                "restart refused before preparation");
            return Err(error);
        }
        // Early, visible refusal of a new restart; the authoritative claim is
        // made under the gate's lock when the restart is requested.
        let running = self.core.0.gate.running_invocations();
        if running > 0 {
            return Err(invocation_refusal(running));
        }
        let pending = self.core.0.runtime.pending_approvals().len();
        if pending > 0 {
            return Err(approval_refusal(pending));
        }
        let plan = self.targets.prepare(binding).await?;
        let proof = self.observe_preflight(None).await?;
        let mut state = self.state.lock().unwrap();
        if state.prepared.len() == 32 {
            state.prepared.pop_front();
        }
        state
            .prepared
            .retain(|p| p.binding.operation_id != binding.operation_id);
        state.prepared.push_back(Prepared {
            binding: binding.clone(),
            plan,
            proof,
            ledger_fence: None,
        });
        Ok(AdminInspection::Restart(binding.clone()))
    }
    fn commit_request(
        &self,
        binding: RestartBinding,
        admission: CommitAdmission,
    ) -> Result<AdminAccepted, AdminFailure> {
        self.check_request(&binding)?;
        let mut state = self.state.lock().unwrap();
        let active = self.canonical(&state, &binding)?;
        if let Some(pending) = self.resolving(&state, &binding, active)? {
            // Keep a joining audit mapping visible to the host drain. Joining
            // never owns the effect or completes before the canonical outcome.
            let mapping = self.mapping_admission()?;
            let join = active.map_or(
                DiagnosticJoin::Resolution(pending.owner()),
                DiagnosticJoin::Attempt,
            );
            self.register_diagnostic_join(join, &binding.operation_id)?;
            let audit = admission.restart_audit();
            return Ok(admission.register(pending.join(audit, mapping)));
        }
        if let Some(id) = active {
            self.register_diagnostic_join(DiagnosticJoin::Attempt(id), &binding.operation_id)?;
            let audit = admission.restart_audit();
            return Ok(admission.register(Box::pin(async move {
                audit.bind(&public_id(id)?).await?;
                Ok(AdminExecutionOutcome::AwaitRestartRecovery)
            })));
        }
        self.check_child_reap(&binding)?;
        let position = state
            .prepared
            .iter()
            .position(|p| p.binding == binding)
            .ok_or_else(|| {
                refused(
                    RestartRefusalReason::ProofExpired,
                    "inspection proof missing or expired",
                )
            })?;
        let prepared = state.prepared.remove(position).unwrap();
        let revision = admission.undisposed_revision().ok_or_else(conflict)?;
        let audit = admission.restart_audit();
        let target = match prepared.plan {
            TargetPlan::Resolve(plan) => {
                let lease = self
                    .core
                    .reserve_resolution(RestartResolution {
                        target_id: binding.target_id.clone(),
                        operation_id: binding.operation_id.clone(),
                    })
                    .map_err(preflight_error)?;
                let (pending, result) = PendingResolution::new(binding.clone());
                state.resolving = Some(pending);
                let owner = self.clone();
                let start = ResolutionStart {
                    binding: prepared.binding,
                    proof: prepared.proof,
                    plan,
                    revision,
                    lease,
                };
                // Only this post-confirmation, post-Start continuation owns a
                // resolver spawn. The audit row already exists for replay.
                return Ok(admission.register(Box::pin(async move {
                    owner.resolve_and_admit(start, audit, result).await
                })));
            }
            TargetPlan::Fixed(target) => target,
        };
        let mapping = self.mapping_admission()?;
        let (decision, progress_changed) = self.admit_proof(
            &prepared.proof,
            prepared.ledger_fence.as_ref(),
            AdmissionConditions {
                binding: &binding,
                policy: preparation_policy(&binding, target.timeout()),
                undisposed: revision,
                reservation: None,
            },
        );
        let id = match decision {
            Err(error) if progress_changed => {
                let runtime = self.core.0.runtime.clone();
                let source = self.recipes.clone();
                let ledgers = prepared.proof.ledgers.clone();
                state.prepared.push_back(Prepared {
                    plan: TargetPlan::Fixed(target),
                    ..prepared
                });
                return Err(admission.reobserve(
                    error,
                    Box::pin(async move {
                        match read_ledger_refusal(&runtime, &*source, Some(&ledgers)).await? {
                            Some(refusal) => Err(refusal.failure),
                            None => Ok(()),
                        }
                    }),
                ));
            }
            other => other?,
        };
        state.resolving = None;
        Self::set_active(&mut state, binding, id);
        let owner = self.clone();
        Ok(admission.register(Box::pin(async move {
            owner.bind_audit(id, audit, mapping).await?;
            owner.finish_restart(id, *target, None).await
        })))
    }
    fn register_diagnostic_join(
        &self,
        join: DiagnosticJoin<'_>,
        operation: &AdminId,
    ) -> Result<(), AdminFailure> {
        let mut state = self.core.0.state.lock().unwrap();
        let still_current = match join {
            DiagnosticJoin::Attempt(attempt) => state.id == Some(attempt),
            DiagnosticJoin::Resolution(owner) => state
                .resolution
                .as_ref()
                .is_some_and(|r| &r.identity.operation_id == owner),
        };
        // A cancellation may also have begun after inspection: no alias for it.
        if !still_current
            || (matches!(join, DiagnosticJoin::Attempt(_)) && state.owned_cancel().is_some())
        {
            return Err(join_refused());
        }
        if !state.join_diagnostic(operation) {
            return Err(refused(
                RestartRefusalReason::AdmissionClosed,
                "the shared restart cannot accept more joining operations",
            ));
        }
        Ok(())
    }
    fn mapping_admission(&self) -> Result<runtime::quiesce::HostCommandPermit, AdminFailure> {
        // Keep #710's host drain open until the durable restart-ID mapping
        // is acknowledged; a fast empty runtime must not seal before then.
        self.core.0.gate.enter_admin_audit().map_err(|_| conflict())
    }
    fn set_active(state: &mut PublicState, binding: RestartBinding, id: RestartId) {
        state.active = Some(Active { binding, id });
        state.cancelled = None;
    }
    fn admit_proof(
        &self,
        proof: &RecipeProof,
        ledger_fence: Option<&storage::ThreadLedgerObservation>,
        conditions: AdmissionConditions<'_>,
    ) -> (Result<RestartId, AdminFailure>, bool) {
        let preparation_source = Some(Arc::new(RecipeSourceProof {
            source: self.recipes.clone(),
            bindings: proof.bindings.clone(),
            ledgers: proof.ledgers.clone(),
            preflight: proof.preflight.clone(),
        }));
        let mut progress_changed = false;
        let mut recipes = Some(proof.recipes.clone());
        let decision = self.graphs.admit(conditions.undisposed, &mut || {
            self.check_request(conditions.binding)?;
            self.check_child_reap(conditions.binding)?;
            let recipes = recipes.take().ok_or_else(conflict)?;
            proof
                .bindings
                .with_current(|| {
                    if let Err(error) = self
                        .core
                        .0
                        .runtime
                        .validate_restart_preflight(&proof.preflight, &recipes)
                    {
                        progress_changed =
                            matches!(error, runtime::RuntimeError::RestartObservationChanged);
                        return Err(preflight_error(error));
                    }
                    if (ledger_fence.is_none() && !proof.ledgers.is_empty())
                        || ledger_fence.is_some_and(|l| !l.is_current())
                    {
                        progress_changed = true;
                        return Err(ledger_changed());
                    }
                    self.core
                        .request_at_boundary(
                            Some(recipes),
                            conditions.policy,
                            preparation_source.clone(),
                            Some(conditions.binding.operation_id.clone()),
                            ledger_fence,
                            conditions.reservation,
                        )
                        .map_err(|error| match error {
                            runtime::RuntimeError::RestartRefusedByInvocations { running } => {
                                invocation_refusal(running)
                            }
                            runtime::RuntimeError::RestartRefusedByApprovals { pending } => {
                                approval_refusal(pending)
                            }
                            runtime::RuntimeError::RestartLedgerChanged => {
                                progress_changed = true;
                                ledger_changed()
                            }
                            error => preflight_error(error),
                        })
                })
                .ok_or_else(binding_changed)?
        });
        (decision, progress_changed)
    }
    async fn bind_audit(
        &self,
        id: RestartId,
        audit: RestartAuditBinding,
        mapping: runtime::quiesce::HostCommandPermit,
    ) -> Result<(), AdminFailure> {
        if let Err(error) = audit.bind(&public_id(id)?).await {
            self.core
                .preparation_stage(id, PreparationStage::AuditMapping);
            self.core
                .cancel_for_failure(id, PreparationFailure::AuditUnavailable, None);
            return Err(error);
        }
        drop(mapping);
        Ok(())
    }
    async fn finish_restart(
        &self,
        id: RestartId,
        target: RestartTarget,
        resolved_binding: Option<RestartBinding>,
    ) -> Result<AdminExecutionOutcome, AdminFailure> {
        if self.core.wait_sealed(id).await.is_err() {
            let outcome = if self
                .core
                .preparation_diagnostic(id)
                .is_some_and(|d| !d.retryable)
            {
                AdminOutcome::Failed
            } else {
                AdminOutcome::Cancelled
            };
            return Ok(AdminExecutionOutcome::Complete(outcome));
        }
        self.core
            .preparation_stage(id, PreparationStage::TargetValidation);
        match self.capture_checked(id, target, resolved_binding).await {
            Ok(target) => {
                self.finalization
                    .finalize(self.core.clone(), id, self.targets.current.clone(), target)
                    .await
            }
            Err(_) => {
                self.core
                    .cancel_for_failure(id, PreparationFailure::TargetChanged, None);
                Ok(AdminExecutionOutcome::Complete(AdminOutcome::Failed))
            }
        }
    }
    async fn capture_checked(
        &self,
        id: RestartId,
        target: RestartTarget,
        binding: Option<RestartBinding>,
    ) -> Result<CaptureCheckedTarget, AdminFailure> {
        if let Some(binding) = &binding {
            self.targets.recheck_catalog(binding).await?;
        }
        let target = target
            .before_capture(
                &self.targets.current,
                self.targets.limits,
                cancelled(self.core.clone(), id),
            )
            .await
            .map_err(|_| {
                refused(
                    RestartRefusalReason::TargetExecutableChanged,
                    "target executable changed",
                )
            })?;
        if let Some(binding) = binding {
            self.targets.recheck_catalog(&binding).await?;
            let targets = self.targets.clone();
            return Ok(target.with_selection_check(move || targets.check_at_exec(&binding)));
        }
        Ok(target)
    }
}
impl AdminFacade for PublicRestartCoordinator {
    fn inspect<'a>(
        &'a self,
        intent: &'a AdminIntent,
        connection: &'a VerifiedConnection,
    ) -> AdminIo<'a, AdminInspection> {
        Box::pin(async move {
            supported()?;
            intent.validate().map_err(|_| invalid())?;
            if !connection.matches(connection.epoch()) {
                return Err(conflict());
            }
            match intent {
                LifecycleCommand::Restart(RestartCommand::Request(RestartRequest::Planned(
                    request,
                ))) => self.inspect_request(&request.binding).await,
                LifecycleCommand::Restart(RestartCommand::Interrupt(request)) => {
                    self.inspect_interrupt(&request.binding, connection)?;
                    Ok(AdminInspection::Interrupt(request.binding.clone()))
                }
                _ => Err(invalid()),
            }
        })
    }
    fn recheck_before_commit<'a>(&'a self, intent: &'a AdminIntent) -> AdminIo<'a, ()> {
        Box::pin(async move {
            let LifecycleCommand::Restart(RestartCommand::Request(RestartRequest::Planned(
                request,
            ))) = intent
            else {
                return Ok(());
            };
            self.refresh_prepared(&request.binding).await
        })
    }
    fn commit(
        &self,
        intent: AdminIntent,
        expected: AdminInspection,
        admission: CommitAdmission,
        connection: &VerifiedConnection,
    ) -> Result<AdminAccepted, AdminFailure> {
        supported()?;
        if !expected.matches(&intent)
            || intent.validate().is_err()
            || !connection.matches(admission.connection().epoch())
        {
            return Err(conflict());
        }
        match intent {
            LifecycleCommand::Restart(RestartCommand::Request(RestartRequest::Planned(
                request,
            ))) => self.commit_request(request.binding, admission),
            LifecycleCommand::Restart(RestartCommand::Interrupt(request)) => {
                self.commit_interrupt(request.binding, admission, connection)
            }
            _ => Err(invalid()),
        }
    }
    fn cancel(&self, intent: &AdminIntent) -> Result<AdminOutcome, AdminFailure> {
        supported()?;
        let LifecycleCommand::Restart(RestartCommand::Cancel(request)) = intent else {
            return Err(invalid());
        };
        if request.expected_core_epoch != self.epoch {
            return Err(conflict());
        }
        let id = {
            let state = self.state.lock().unwrap();
            if state.cancelled.as_ref() == Some(request) {
                return Ok(AdminOutcome::Cancelled);
            }
            state
                .active
                .as_ref()
                .filter(|a| public_id(a.id).as_ref() == Ok(&request.restart_id))
                .map(|a| a.id)
                .ok_or_else(conflict)?
        };
        // The core may wait for a writer ACK: hold no public guard across it.
        // A resend while this runs is refused by the core as a second owner.
        self.core
            .cancel_checked(id, Some(request.expected_revision.get()), None)
            .map_err(|_| conflict())?;
        let mut state = self.state.lock().unwrap();
        if state.active.as_ref().is_some_and(|a| a.id == id) {
            state.cancelled = Some(request.clone());
        }
        Ok(AdminOutcome::Cancelled)
    }
    fn status(&self, connection: &VerifiedConnection) -> Result<AdminView, AdminFailure> {
        self.status_view(connection, None)
    }
    fn status_for(
        &self,
        connection: &VerifiedConnection,
        operation: &AdminId,
    ) -> Result<AdminView, AdminFailure> {
        self.status_view(connection, Some(operation))
    }
    fn query<'a>(
        &'a self,
        query: &'a AdminQuery,
        connection: &'a VerifiedConnection,
    ) -> AdminIo<'a, AdminView> {
        Box::pin(async move {
            if !connection.matches(connection.epoch()) {
                return Err(conflict());
            }
            let reply = match query {
                LifecycleQuery::Restart(RestartQuery::Targets) => {
                    RestartReply::Targets(self.targets.targets(self.epoch).await?)
                }
                LifecycleQuery::Restart(RestartQuery::Status) => return self.status(connection),
                LifecycleQuery::Restart(RestartQuery::StatusFor { operation_id }) => {
                    return self.status_for(connection, operation_id);
                }
                LifecycleQuery::Restart(RestartQuery::ShellBlockers) => {
                    RestartReply::ShellBlockers(self.shell_blockers(connection)?)
                }
                _ => return Err(invalid()),
            };
            reply.validate().map_err(|_| failed())?;
            Ok(LifecycleReply::Restart(reply))
        })
    }
}
fn same_conditions(a: &RestartBinding, b: &RestartBinding) -> bool {
    a.target_id == b.target_id
        && a.expected_core_epoch == b.expected_core_epoch
        && a.target_revision == b.target_revision
        && a.interrupt_on_timeout == b.interrupt_on_timeout
}

/// The one place the request's interrupt choice becomes the lifecycle policy, for
/// a fixed target and for a resolved command target alike. A joiner never reaches
/// it: `same_conditions` admits it only with the same choice.
fn preparation_policy(
    binding: &RestartBinding,
    natural_wait: std::time::Duration,
) -> PreparationPolicy {
    PreparationPolicy {
        natural_wait,
        interrupt_on_timeout: binding.interrupt_on_timeout,
    }
}
fn public_id(id: RestartId) -> Result<AdminId, AdminFailure> {
    Ok(id.public_id())
}
fn admin_id(s: &str) -> Result<AdminId, AdminFailure> {
    AdminId::new(s).map_err(|_| failed())
}
fn error(code: ErrorCode, message: &str) -> AdminFailure {
    WorkbenchError::new(code, message, RetryAdvice::Never)
}
fn conflict() -> AdminFailure {
    error(ErrorCode::Conflict, "restart binding changed")
}
fn join_refused() -> AdminFailure {
    refused(
        RestartRefusalReason::ObservationChanged,
        "the shared restart ended before this request could join",
    )
}
fn invocation_refusal(running: usize) -> AdminFailure {
    classified(
        WorkbenchError::new(
            ErrorCode::Busy,
            runtime::RuntimeError::RestartRefusedByInvocations { running }.to_string(),
            RetryAdvice::UserActionRequired,
        ),
        RestartRefusalReason::InvocationsRunning,
    )
}
fn approval_refusal(pending: usize) -> AdminFailure {
    classified(
        WorkbenchError::new(
            ErrorCode::Busy,
            runtime::RuntimeError::RestartRefusedByApprovals { pending }.to_string(),
            RetryAdvice::UserActionRequired,
        ),
        RestartRefusalReason::ApprovalsPending,
    )
}
fn invalid() -> AdminFailure {
    error(
        ErrorCode::InvalidRequest,
        "restart preflight or confirmation rejected",
    )
}
fn failed() -> AdminFailure {
    error(
        ErrorCode::Internal,
        "restart result unknown; do not repeat the effect",
    )
}
fn supported() -> Result<(), AdminFailure> {
    if cfg!(target_os = "linux") {
        Ok(())
    } else {
        Err(error(
            ErrorCode::UnsupportedCapability,
            "safe restart requires a supported Linux core",
        ))
    }
}
async fn cancelled(core: RestartCoordinator, id: RestartId) {
    let mut changed = core.subscribe();
    loop {
        let snapshot = core.snapshot();
        if snapshot.id != Some(id)
            || matches!(
                snapshot.phase,
                super::RestartPhase::FailedClosed | super::RestartPhase::ShuttingDown
            )
        {
            return;
        }
        if changed.changed().await.is_err() {
            return;
        }
    }
}
