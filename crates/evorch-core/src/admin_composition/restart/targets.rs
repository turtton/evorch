//! Local allowlist composition; target validation remains exclusively in #710.
#[cfg(all(test, target_os = "linux"))]
use crate::restart::public::{LocalTargets, Requirements, RestartSettings};
#[cfg(all(test, target_os = "linux"))]
use core_launcher::handoff::{CurrentElf, HandoffDescription, ProbeLimits};
#[cfg(all(test, target_os = "linux"))]
use std::sync::Arc;

/// The caller shares the recorded current ELF with finalization and the settings with the Update
/// targets. No wire field supplies a directory, target path, argv, environment or probe limits.
#[cfg(all(test, target_os = "linux"))]
pub fn build(
    settings: Arc<RestartSettings>,
    current: Arc<CurrentElf>,
    description: &HandoffDescription,
) -> Arc<LocalTargets> {
    Arc::new(LocalTargets::new(
        settings,
        current,
        Requirements {
            handoff: description.handoff_format,
            restart: description.restart_format,
            snapshot: description.snapshot_format,
            storage_schema: description.schema.maximum,
            protocol: description.protocol,
            platform: description.platform.clone(),
        },
        ProbeLimits::default(),
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
