//! Local allowlist composition; target validation remains exclusively in #710.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use crate::restart::public::{LocalTargets, Requirements};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use core_launcher::handoff::{CurrentElf, ProbeLimits};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use std::{path::PathBuf, sync::Arc};

/// The caller shares the recorded current ELF with finalization. No wire field
/// supplies a directory, target path, argv, environment or probe limits.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub fn build(
    directory: PathBuf,
    current: Arc<CurrentElf>,
) -> Result<Arc<LocalTargets>, workbench_host::bootstrap::BootstrapError> {
    let description = crate::handoff_description::describe()?;
    Ok(Arc::new(LocalTargets::new(
        directory,
        current,
        Requirements {
            handoff: description.handoff_format,
            restart: description.restart_format,
            snapshot: description.snapshot_format,
            storage_schema: description.schema.maximum,
            protocol: description.protocol,
            platform: description.platform,
        },
        ProbeLimits::default(),
    )))
}

#[cfg(all(
    test,
    any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
))]
mod tests;
