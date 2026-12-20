//! Aggregate CPU bandwidth policy, separate from the sandbox's access policy.

use std::{fmt, num::NonZeroU32, path::Path, sync::Arc};

#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(any(target_os = "linux", windows))]
mod project_resolution;
#[cfg(windows)]
mod windows;

#[cfg(any(target_os = "linux", windows))]
const PREPARE: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(any(target_os = "linux", windows))]
fn remaining(deadline: std::time::Instant) -> std::io::Result<std::time::Duration> {
    deadline
        .checked_duration_since(std::time::Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| std::io::ErrorKind::TimedOut.into())
}

type ProjectLimit = dyn Fn(&Path) -> Option<NonZeroU32> + Send + Sync;

/// One budget for the lifetime of a product core and its configuration identity.
pub struct ShellCpuBudget {
    #[cfg(target_os = "linux")]
    linux: linux::Budget,
    #[cfg(windows)]
    windows: windows::Budget,
}

impl fmt::Debug for ShellCpuBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellCpuBudget").finish_non_exhaustive()
    }
}

impl ShellCpuBudget {
    pub fn new(
        config_identity: &str,
        requested: Option<NonZeroU32>,
        project_limit: Arc<ProjectLimit>,
        core_ledger: crate::SpawnLedger,
    ) -> Self {
        let cores = requested.unwrap_or_else(|| {
            let parallelism = std::thread::available_parallelism()
                .inspect_err(|error| tracing::warn!(%error, "cannot determine sandbox CPU count; using a one-core budget"))
                .map_or(1, |n| n.get());
            default_limit(parallelism)
        });
        #[cfg(target_os = "linux")]
        {
            Self {
                linux: linux::Budget::new(config_identity, cores, project_limit, core_ledger),
            }
        }
        #[cfg(windows)]
        {
            // Each Core owns its own unnamed kernel objects.
            let _ = config_identity;
            Self {
                windows: windows::Budget::new(cores, project_limit, core_ledger),
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (config_identity, project_limit, core_ledger);
            tracing::warn!(%cores, "sandbox shell CPU quota requires Linux cgroup v2; not applying");
            Self {}
        }
    }

    /// Bind to a run's canonical project, not to a shell's cwd or GUI state.
    pub fn for_project(self: &Arc<Self>, canonical_root: Option<&Path>) -> ShellCpuPlacement {
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = canonical_root;
        ShellCpuPlacement {
            #[cfg(any(target_os = "linux", windows))]
            budget: Arc::clone(self),
            #[cfg(any(target_os = "linux", windows))]
            project: canonical_root.map(Path::to_owned),
        }
    }
}

fn default_limit(parallelism: usize) -> NonZeroU32 {
    NonZeroU32::new(u32::try_from(parallelism.saturating_sub(1).max(1)).unwrap_or(u32::MAX))
        .expect("positive CPU count")
}

/// A host-created launch setting. It is not part of shell arguments or schemas.
#[derive(Clone, Debug)]
pub struct ShellCpuPlacement {
    #[cfg(any(target_os = "linux", windows))]
    budget: Arc<ShellCpuBudget>,
    #[cfg(any(target_os = "linux", windows))]
    project: Option<std::path::PathBuf>,
}

#[cfg(target_os = "linux")]
impl ShellCpuPlacement {
    pub(crate) fn prepare(self) -> std::io::Result<Option<linux::Placement>> {
        self.budget.linux.prepare(self.project.as_deref())
    }
}

#[cfg(windows)]
impl ShellCpuPlacement {
    pub(crate) fn prepare(
        &self,
        end: Option<std::time::Instant>,
    ) -> Option<windows_security::job::CpuQuota> {
        self.budget.windows.prepare(self.project.as_deref(), end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limit_reserves_one_core_when_possible() {
        for (available, expected) in [(1, 1), (2, 1), (8, 7)] {
            assert_eq!(default_limit(available).get(), expected);
        }
    }
}
