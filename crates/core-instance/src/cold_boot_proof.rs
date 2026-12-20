//! Physical cold ownership is distinct from inherited planned ownership.
use crate::Instance;
use std::sync::Arc;

/// A Linux cold instance's live lifetime lock, actual build and boot epoch.
/// Holding this proof keeps the instance (and its lock) alive. It confers no
/// database or manifest authority: recovery must also validate startup leases
/// and consume one unique, complete clean seal through the writer.
///
/// Durable state cannot reconstruct physical ownership:
/// ```compile_fail
/// let _: core_instance::ColdBootProof = serde_json::from_str("{}").unwrap();
/// ```
pub struct ColdBootProof {
    instance: Arc<Instance>,
    epoch: u64,
    build: String,
}

impl std::fmt::Debug for ColdBootProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColdBootProof")
            .field("config_identity", &self.config_identity())
            .field("epoch", &self.epoch)
            .field("build", &self.build)
            .finish_non_exhaustive()
    }
}

impl ColdBootProof {
    pub fn config_identity(&self) -> &str {
        self.instance.config.identity()
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn build(&self) -> &str {
        &self.build
    }
}

#[cfg(target_os = "linux")]
impl Instance {
    /// Issue before ordinary admission. The caller supplies the new core's
    /// nonzero epoch; build identity comes from the running ELF, not storage.
    /// An inherited instance cannot turn planned evidence into cold authority,
    /// and each cold instance can issue only one proof.
    pub fn cold_boot_proof(self: &Arc<Self>, epoch: u64) -> std::io::Result<ColdBootProof> {
        let fresh = self
            .cold_proof
            .as_ref()
            .filter(|_| epoch != 0)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cold proof requires a cold instance and a nonzero boot epoch",
                )
            })?;
        let build = crate::handoff::running_elf_identity()?;
        fresh.set(()).map_err(|()| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "cold proof already issued",
            )
        })?;
        Ok(ColdBootProof {
            instance: self.clone(),
            epoch,
            build,
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{ConfigIdentity, InstanceError, LaunchGuard};

    #[test]
    fn cold_boot_proof_retains_the_real_lifetime_lock() {
        // A concurrent test's child can retain a forked launch FD until exec.
        crate::run_isolated_test(
            "cold_boot_proof::tests::cold_boot_proof_retains_the_real_lifetime_lock",
            check_cold_boot_proof_lifetime,
        );
    }

    fn check_cold_boot_proof_lifetime() {
        let temp = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        let launch = LaunchGuard::acquire(&config).unwrap();
        // Config data stays in the test directory; the normal short IPC parent
        // is required because TMPDIR may exceed the Unix socket path limit.
        let ipc = std::path::Path::new("/tmp");
        let instance = Arc::new(Instance::acquire(&launch, ipc).unwrap());
        let proof = instance.cold_boot_proof(2).unwrap();
        assert_eq!(proof.config_identity(), config.identity());
        assert_eq!(proof.epoch(), 2);
        assert_eq!(
            proof.build(),
            crate::handoff::running_elf_identity().unwrap()
        );
        assert_eq!(
            instance.cold_boot_proof(2).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(instance.cold_boot_proof(3).is_err());
        drop(instance);
        drop(launch);
        let competing = LaunchGuard::acquire(&config).unwrap();
        assert!(matches!(
            Instance::acquire(&competing, ipc),
            Err(InstanceError::AlreadyRunning)
        ));
        drop(proof);
        Instance::acquire(&competing, ipc).unwrap();
    }

    #[test]
    fn inherited_or_zero_epoch_instances_cannot_issue_cold_proof() {
        let temp = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        let launch = LaunchGuard::acquire(&config).unwrap();
        let mut instance =
            Arc::new(Instance::acquire(&launch, std::path::Path::new("/tmp")).unwrap());
        assert!(instance.cold_boot_proof(0).is_err());
        // The private origin installed by adopt_handoff, never a boot-mode flag
        // supplied by persistence or a caller of the proof API.
        Arc::get_mut(&mut instance).unwrap().cold_proof = None;
        assert!(instance.cold_boot_proof(2).is_err());
    }
}
