//! Single owner of the post-audit, pre-admission operation. Observations can
//! be refreshed; the resolver argv is consumed exactly once.
use super::{local::CommandPlan, resolver::ResolveError, *};
use runtime::quiesce::HostCommandPermit;
use std::time::Duration;
use tokio::{sync::watch, time::Instant};

const POST_RESOLVE_OBSERVATION_BUDGET: Duration = Duration::from_secs(10);
const POST_RESOLVE_OBSERVATIONS: usize = 5;
type ResolutionResult = Option<Result<RestartId, AdminOutcome>>;

pub(super) struct PendingResolution {
    binding: RestartBinding,
    result: watch::Receiver<ResolutionResult>,
}
impl PendingResolution {
    pub(super) fn new(binding: RestartBinding) -> (Self, watch::Sender<ResolutionResult>) {
        let (send, result) = watch::channel(None);
        (Self { binding, result }, send)
    }
    pub(super) fn join(
        &self,
        audit: RestartAuditBinding,
        mapping: HostCommandPermit,
    ) -> AdminContinuation {
        let mut result = self.result.clone();
        Box::pin(async move {
            let resolved = *result
                .wait_for(Option::is_some)
                .await
                .map_err(|_| failed())?;
            match resolved.expect("waited for result") {
                Ok(id) => {
                    audit.bind(&public_id(id)?).await?;
                    drop(mapping);
                    Ok(AdminExecutionOutcome::AwaitRestartRecovery)
                }
                Err(outcome) => Ok(AdminExecutionOutcome::Complete(outcome)),
            }
        })
    }
}

pub(super) struct ResolutionStart {
    pub(super) binding: RestartBinding,
    pub(super) proof: RecipeProof,
    pub(super) plan: CommandPlan,
    pub(super) revision: Revision,
    pub(super) lease: ResolutionLease,
}

enum ResolutionFailure {
    Command(ResolveError),
    ShutdownOrStop,
    LedgerUnavailable,
    Catalog,
    Target,
    Admission,
}
impl ResolutionFailure {
    fn reason(&self) -> &'static str {
        match self {
            Self::Command(error) => error.reason(),
            Self::ShutdownOrStop => "cancelled",
            Self::LedgerUnavailable => "resolver child ledger unavailable",
            Self::Catalog => "target catalog changed or unavailable",
            Self::Target => "target executable or handoff format incompatible",
            Self::Admission => "restart admission changed or could not be confirmed",
        }
    }
    fn outcome(&self) -> AdminOutcome {
        match self {
            Self::Command(ResolveError::Cancelled) | Self::ShutdownOrStop => {
                AdminOutcome::Cancelled
            }
            Self::Command(ResolveError::Reap) => AdminOutcome::Unknown,
            Self::Catalog | Self::Admission => AdminOutcome::Conflict,
            _ => AdminOutcome::Failed,
        }
    }
}

impl PublicRestartCoordinator {
    pub(super) fn resolving<'a>(
        &self,
        state: &'a PublicState,
        binding: &RestartBinding,
    ) -> Result<Option<&'a PendingResolution>, AdminFailure> {
        let Some(pending) = state
            .resolving
            .as_ref()
            .filter(|p| p.result.has_changed().is_ok())
        else {
            return Ok(None);
        };
        if !same_conditions(&pending.binding, binding) {
            return Err(refused(
                "a resolver with different target conditions already owns the reservation",
            ));
        }
        Ok(Some(pending))
    }

    pub(super) async fn resolve_and_admit(
        &self,
        mut start: ResolutionStart,
        audit: RestartAuditBinding,
        result: watch::Sender<ResolutionResult>,
    ) -> Result<AdminExecutionOutcome, AdminFailure> {
        let decision = self.prepare_resolved(&mut start).await;
        let ResolutionStart { binding, lease, .. } = start;
        let (id, target, mapping) = match decision {
            Ok(promoted) => promoted,
            Err(failure) => {
                // Only bounded static reasons; no process output, paths or argv.
                tracing::warn!(target: crate::logging::RESTART_DIAGNOSTIC_TARGET,
                    operation = %binding.operation_id.as_str(), target_id = %binding.target_id.as_str(),
                    reason = failure.reason(), "restart resolver did not reach preparation");
                let outcome = failure.outcome();
                result.send_replace(Some(Err(outcome)));
                drop(result);
                drop(lease);
                return Ok(AdminExecutionOutcome::Complete(outcome));
            }
        };
        drop(lease);
        if let Err(error) = self.bind_audit(id, audit, mapping).await {
            result.send_replace(Some(Err(AdminOutcome::Unknown)));
            return Err(error);
        }
        result.send_replace(Some(Ok(id)));
        self.finish_restart(id, target, Some(binding)).await
    }

    async fn prepare_resolved(
        &self,
        start: &mut ResolutionStart,
    ) -> Result<(RestartId, RestartTarget, HostCommandPermit), ResolutionFailure> {
        let cancel = start.lease.cancellation();
        tokio::select! {
            biased;
            _ = resolver::cancelled(cancel.clone()) => return Err(ResolutionFailure::ShutdownOrStop),
            checked = self.targets.recheck_catalog(&start.binding) => checked.map_err(|_| ResolutionFailure::Catalog)?,
        }
        let ledger = self
            .core
            .0
            .runtime
            .spawn_ledger()
            .ok_or(ResolutionFailure::LedgerUnavailable)?;
        let output = resolver::resolve(&start.plan.argv, start.plan.budget, ledger, cancel.clone())
            .await
            .map_err(ResolutionFailure::Command)?;
        // A changed revision does not authorize probing another config or
        // running a second resolver. The probe owns its own cancel/reap.
        tokio::select! {
            biased;
            _ = resolver::cancelled(cancel.clone()) => return Err(ResolutionFailure::ShutdownOrStop),
            checked = self.targets.recheck_catalog(&start.binding) => checked.map_err(|_| ResolutionFailure::Catalog)?,
        }
        let target = self
            .targets
            .preflight_resolved(
                &start.binding,
                &start.plan,
                &output,
                resolver::cancelled(cancel.clone()),
            )
            .await;
        if *cancel.borrow() {
            return Err(ResolutionFailure::ShutdownOrStop);
        }
        let target = target.map_err(|_| ResolutionFailure::Target)?;
        let deadline = Instant::now() + POST_RESOLVE_OBSERVATION_BUDGET;
        let admitted = tokio::select! {
            biased;
            _ = resolver::cancelled(cancel.clone()) => return Err(ResolutionFailure::ShutdownOrStop),
            result = tokio::time::timeout_at(deadline, self.admit_resolved(start, target.timeout(), deadline)) => result,
        };
        match admitted {
            Ok(Ok((id, mapping))) => Ok((id, target, mapping)),
            // Covers cancellation between the select poll and the synchronous
            // transition. A revoked lease cannot claim admission.
            _ if *cancel.borrow() => Err(ResolutionFailure::ShutdownOrStop),
            Ok(Err(failure)) => Err(failure),
            Err(_) => Err(ResolutionFailure::Admission),
        }
    }

    async fn admit_resolved(
        &self,
        start: &mut ResolutionStart,
        timeout: Duration,
        deadline: Instant,
    ) -> Result<(RestartId, HostCommandPermit), ResolutionFailure> {
        // Changes to authority/member identity are refusals; ordinary progress
        // may reobserve. Preserve #883's baseline across the whole build.
        start.proof = self
            .observe_preflight(Some(&start.proof))
            .await
            .map_err(|_| ResolutionFailure::Admission)?;
        let mut fence = None;
        for n in 0..POST_RESOLVE_OBSERVATIONS {
            self.refresh_proof(&mut start.proof, &mut fence)
                .await
                .map_err(|_| ResolutionFailure::Admission)?;
            self.targets
                .recheck_catalog(&start.binding)
                .await
                .map_err(|_| ResolutionFailure::Catalog)?;
            // The original undisposed revision is still authoritative: admit
            // verifies it and emptiness under the same collector lock as #883.
            let (decision, progress, mapping) = {
                let mut state = self.state.lock().unwrap();
                if Instant::now() >= deadline {
                    return Err(ResolutionFailure::Admission);
                }
                let mapping = self
                    .mapping_admission()
                    .map_err(|_| ResolutionFailure::Admission)?;
                let (decision, progress) = self.admit_proof(
                    &start.proof,
                    fence.as_ref(),
                    AdmissionConditions {
                        binding: &start.binding,
                        timeout,
                        undisposed: start.revision,
                        reservation: Some(&start.lease),
                    },
                );
                if let Ok(id) = decision.as_ref() {
                    Self::set_active(&mut state, start.binding.clone(), *id);
                }
                (decision, progress, mapping)
            };
            match decision {
                Ok(id) => return Ok((id, mapping)),
                Err(_) if progress && n + 1 < POST_RESOLVE_OBSERVATIONS => continue,
                Err(_) => return Err(ResolutionFailure::Admission),
            }
        }
        unreachable!("bounded admission loop returns its last decision")
    }
}
