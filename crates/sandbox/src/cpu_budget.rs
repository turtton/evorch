//! Aggregate CPU bandwidth policy, separate from the sandbox's access policy.

use std::{fmt, num::NonZeroU32, path::Path, sync::Arc};

#[cfg(target_os = "linux")]
pub(crate) mod linux;

type ProjectLimit = dyn Fn(&Path) -> Option<NonZeroU32> + Send + Sync;

/// One budget for the lifetime of a product core and its configuration identity.
pub struct ShellCpuBudget {
    #[cfg(target_os = "linux")]
    linux: linux::Budget,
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
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (config_identity, project_limit, core_ledger);
            tracing::warn!(%cores, "sandbox shell CPU quota requires Linux cgroup v2; not applying");
            Self {}
        }
    }

    /// Bind to a run's canonical project, not to a shell's cwd or GUI state.
    pub fn for_project(self: &Arc<Self>, canonical_root: Option<&Path>) -> ShellCpuPlacement {
        #[cfg(not(target_os = "linux"))]
        let _ = canonical_root;
        ShellCpuPlacement {
            #[cfg(target_os = "linux")]
            budget: Arc::clone(self),
            #[cfg(target_os = "linux")]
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
    #[cfg(target_os = "linux")]
    budget: Arc<ShellCpuBudget>,
    #[cfg(target_os = "linux")]
    project: Option<std::path::PathBuf>,
}

#[cfg(target_os = "linux")]
impl ShellCpuPlacement {
    pub(crate) fn prepare(self) -> std::io::Result<Option<linux::Placement>> {
        self.budget.linux.prepare(self.project.as_deref())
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
