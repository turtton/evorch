//! Cold authority is scoped to the one seal consumed by this actual boot.
use super::*;
use storage::recovery::restart::{
    RestartDisposition, RestartMutation, RestartPhase, RestartTransaction,
    clean_stop::{ColdBoot, GenuineSeal},
};

/// Live instance and storage capabilities, not a serialized boot-mode flag.
/// Prepared here, consumed only by a same-ID adoption CAS/readback.
pub struct ColdRestartBoot {
    runtime: Weak<Shared>,
    physical: core_instance::ColdBootProof,
    storage: ColdBoot,
    attempted: Option<CleanAdoptionAttempt>,
}

#[derive(PartialEq, Eq)]
struct CleanAdoptionAttempt {
    id: String,
    revision: u64,
    digest: String,
}

impl From<&GenuineSeal> for CleanAdoptionAttempt {
    fn from(seal: &GenuineSeal) -> Self {
        Self {
            id: seal.id().into(),
            revision: seal.revision(),
            digest: seal.digest().into(),
        }
    }
}

impl std::fmt::Debug for ColdRestartBoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColdRestartBoot")
            .field("physical", &self.physical)
            .field("storage", &self.storage)
            .finish_non_exhaustive()
    }
}

impl ColdRestartBoot {
    /// Read-only inspection and current-authority comparison before adoption.
    pub fn storage_evidence(&self) -> &ColdBoot {
        &self.storage
    }
}

#[derive(Debug)]
pub struct ColdRestartAdoptionError {
    pub error: RuntimeError,
    pub failure: RestartAdoptionFailure,
    pub boot: ColdRestartBoot,
    pub seal: GenuineSeal,
}

impl std::fmt::Display for ColdRestartAdoptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}
impl std::error::Error for ColdRestartAdoptionError {}

pub(super) struct AdoptedCleanStop {
    pub(super) boot: ColdRestartBoot,
    pub(super) seal: GenuineSeal,
}

impl AgentRuntime {
    /// The core supplies its compiled snapshot format and newly issued physical
    /// proof after acquiring the instance lock and ending exclusive DB startup.
    /// This API neither classifies old headers nor publishes any endpoints.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub fn prepare_clean_cold_boot(
        &self,
        physical: core_instance::ColdBootProof,
        startup: storage::RecoveryStartupComplete,
        ownership_root: &std::path::Path,
        snapshot_version: u32,
    ) -> Result<ColdRestartBoot, RuntimeError> {
        if self.has_restart_adoption() || snapshot_version == 0 {
            return Err(error("cold boot proof cannot replace startup adoption"));
        }
        self.validate_recovery_startup(&startup, ownership_root)?;
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let identity = storage::recovery::restart::clean_stop::ColdBootIdentity {
            db_identity: store
                .with_database(|db| db.retention_identity())
                .map_err(error)?,
            config_identity: physical.config_identity().into(),
            epoch: physical.epoch(),
            build: physical.build().into(),
            handoff_version: core_instance::HANDOFF_FORMAT_VERSION,
            snapshot_version,
            storage_version: *storage::supported_schema_versions().map_err(error)?.end(),
        };
        let storage = ColdBoot::from_startup(
            identity,
            startup,
            &store.handle,
            &store.db_path,
            ownership_root,
        )
        .map_err(error)?;
        // The proof passed its checks: this is the build the process runs as.
        let _ = self.shared.boot_build.set(physical.build().to_owned());
        Ok(ColdRestartBoot {
            runtime: Arc::downgrade(&self.shared),
            physical,
            storage,
            attempted: None,
        })
    }

    /// No task or provider request is started by consuming the seal. On an
    /// uncertain ACK the caller retains these same capabilities and seal; a
    /// retry reads back this ID rather than issuing another capture/adoption.
    pub fn adopt_clean_restart(
        &self,
        mut boot: ColdRestartBoot,
        seal: GenuineSeal,
    ) -> Result<(), Box<ColdRestartAdoptionError>> {
        if let Err((error, failure)) = self.validate_clean_restart_adoption(&mut boot, &seal) {
            return Err(Box::new(ColdRestartAdoptionError {
                error,
                failure,
                boot,
                seal,
            }));
        }
        self.shared
            .cold_adoption
            .set(AdoptedCleanStop { boot, seal })
            .map_err(|adopted| {
                Box::new(ColdRestartAdoptionError {
                    error: error("cold adoption already installed"),
                    failure: RestartAdoptionFailure::Rejected,
                    boot: adopted.boot,
                    seal: adopted.seal,
                })
            })
    }

    fn validate_clean_restart_adoption(
        &self,
        boot: &mut ColdRestartBoot,
        seal: &GenuineSeal,
    ) -> Result<(), (RuntimeError, RestartAdoptionFailure)> {
        use RestartAdoptionFailure::{Rejected, Unconfirmed};
        if !Weak::ptr_eq(&boot.runtime, &Arc::downgrade(&self.shared))
            || self.has_restart_adoption()
        {
            return Err((error("foreign or already adopted cold boot"), Rejected));
        }
        let attempt = CleanAdoptionAttempt::from(seal);
        if boot.attempted.as_ref().is_some_and(|old| old != &attempt) {
            return Err((error("cannot retry adoption of a different seal"), Rejected));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| (error("no run store"), Rejected))?;
        let before = store
            .with_database(|db| db.restart_transaction(seal.id()))
            .map_err(|err| (error(err), Unconfirmed))?
            .ok_or_else(|| (error("clean restart missing"), Rejected))?;
        let write = match before.phase {
            RestartPhase::Sealed => {
                storage::timed_startup_step("cold_restart.validate_clean_stop", None, || {
                    store.with_database(|db| db.validate_clean_stop_current(&boot.storage, seal))
                })
                .map_err(|err| (error(err), Rejected))?;
                boot.attempted = Some(attempt);
                Some(store.handle.mutate_restart(
                    seal.id().into(),
                    Some(seal.revision()),
                    RestartMutation::AdoptCleanStop {
                        seal_digest: seal.digest().into(),
                        boot: boot.storage.clone(),
                    },
                ))
            }
            RestartPhase::Adopted
                if boot.attempted.as_ref() == Some(&attempt)
                    && before.adopted_epoch == Some(boot.physical.epoch())
                    && before.adopted_build.as_deref() == Some(boot.physical.build()) =>
            {
                None
            }
            _ => return Err((error("clean restart is not adoptable"), Rejected)),
        };
        store
            .with_database(|db| db.adopted_clean_stop(&boot.storage, seal, false))
            .map_err(|readback| {
                let reason = write.and_then(Result::err).map_or_else(
                    || readback.to_string(),
                    |write| format!("{write}; {readback}"),
                );
                (error(reason), Unconfirmed)
            })?;
        Ok(())
    }

    /// The build this process runs as, when it is known: a planned handoff's successor build,
    /// or the build of the cold boot proof that passed its checks. Never inferred.
    pub(crate) fn running_build(&self) -> Option<String> {
        self.shared
            .planned_adoption
            .get()
            .map(|proof| proof.successor_build().to_owned())
            .or_else(|| self.shared.boot_build.get().cloned())
    }

    /// Test fixture: names the build this runtime runs as (once).
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn set_running_build_for_fixture(&self, build: &str) -> Result<(), RuntimeError> {
        self.shared
            .boot_build
            .set(build.to_owned())
            .map_err(|_| error("fixture running build already fixed"))
    }

    /// Test fixture: the next intent save after a snapshot commit of `run` whose history holds
    /// at least `checkpoints` checkpoints fails (the commit is on disk, the intent is not).
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn arm_save_fault_after_checkpoint_commit_for_tests(&self, run: RunId, checkpoints: usize) {
        self.shared
            .quiesce
            .arm_save_fault_after_checkpoint_commit(run, checkpoints);
    }

    pub(super) fn has_restart_adoption(&self) -> bool {
        self.has_planned_restart_handoff() || self.shared.cold_adoption.get().is_some()
    }

    pub(super) fn read_adopted_recovery(
        &self,
        completed: bool,
    ) -> Result<RestartTransaction, RuntimeError> {
        let Some(adopted) = self.shared.cold_adoption.get() else {
            return self.read_adopted_restart(completed);
        };
        if self.has_planned_restart_handoff() {
            return Err(error("mixed planned and cold authority"));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        store
            .with_database(|db| {
                db.adopted_clean_stop(&adopted.boot.storage, &adopted.seal, completed)
            })
            .map_err(error)
    }

    /// A cold proof authorizes only its own transaction and pending component,
    /// never another manifest in this database or a separate startup scan.
    pub fn require_recovery_manifest(&self, manifest: &str) -> Result<(), RuntimeError> {
        if self.shared.cold_adoption.get().is_none() {
            return self.require_planned_manifest(manifest);
        }
        let tx = self.read_adopted_recovery(false)?;
        if tx.components.iter().any(|component| {
            component.manifest_id == manifest
                && component.disposition == RestartDisposition::RetryPending
        }) {
            Ok(())
        } else {
            Err(error(
                "manifest is not eligible in the adopted clean restart",
            ))
        }
    }
}

fn error(reason: impl ToString) -> RuntimeError {
    crate::quiesce::runtime::error(reason)
}
