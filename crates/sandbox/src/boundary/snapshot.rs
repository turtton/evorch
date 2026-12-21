//! The validated snapshot of a boundary that one wrap or one file-tool call uses (ADR 0052).
//!
//! A snapshot reads the allowed directories once and resolves every host
//! region once. A thread read-only directory keeps the canonical path it was
//! captured at and is admitted only while its pinned identity still matches,
//! so a replaced or substituted root is left out instead of being resolved
//! into a different grant. Nothing reads a region's path again afterwards:
//! file tools select from the snapshot's roots, and a backend that compiles
//! rules from it names the same roots.

use std::path::{Path, PathBuf};

use super::{MountPlan, PathAccess, RegionIdentity, SandboxBoundary};
use crate::SandboxError;

/// One host region of a snapshot, in mount order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRegion {
    /// The canonical root, validated when the snapshot was taken.
    pub root: PathBuf,
    pub access: PathAccess,
    /// Set for a thread read-only directory; opening below it verifies it again.
    pub identity: Option<RegionIdentity>,
}

/// An immutable, validated view of a [`SandboxBoundary`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BoundarySnapshot {
    regions: Vec<SnapshotRegion>,
    missing: Vec<PathBuf>,
}

impl BoundarySnapshot {
    /// The regions that resolved, in mount order: a later region wins where two overlap.
    pub fn regions(&self) -> &[SnapshotRegion] {
        &self.regions
    }

    /// The access granted at the canonical `path`: the last region whose root covers it.
    pub fn access(&self, path: &Path) -> Option<PathAccess> {
        self.regions
            .iter()
            .rev()
            .find(|region| path.starts_with(&region.root))
            .map(|region| region.access)
    }

    /// Required roots (the project root, the scratch, read-write regions) that did not resolve.
    pub fn missing_required(&self) -> &[PathBuf] {
        &self.missing
    }

    /// Refuses a snapshot with a missing required root, before anything is launched with it.
    pub fn require_complete(&self) -> Result<(), SandboxError> {
        match self.missing.first() {
            None => Ok(()),
            Some(path) => Err(SandboxError::InvalidSpec {
                detail: format!("boundary root does not exist: {}", path.display()),
            }),
        }
    }
}

impl SandboxBoundary {
    /// Takes the validated snapshot of this boundary as it is now.
    ///
    /// Optional regions, automatic caches and thread directories that do not
    /// resolve are left out; a required root that does not resolve is recorded
    /// in [`BoundarySnapshot::missing_required`].
    pub fn snapshot(&self) -> BoundarySnapshot {
        BoundarySnapshot::from_plan(self.mount_plan(self.scratch(), false))
    }
}

#[cfg(any(target_os = "macos", all(test, unix)))]
impl BoundarySnapshot {
    pub(crate) fn from_regions(regions: Vec<SnapshotRegion>) -> Self {
        Self {
            regions,
            missing: Vec::new(),
        }
    }
}

impl BoundarySnapshot {
    /// Validates the host regions of `plan`, keeping the roots it already resolved.
    pub(crate) fn from_plan(plan: MountPlan) -> Self {
        let mut snapshot = Self::default();
        for mount in plan.mounts.into_iter().filter(|mount| mount.host_region) {
            match resolve_root(&mount.host, mount.identity, mount.fixed_root) {
                Some(root) => snapshot.regions.push(SnapshotRegion {
                    root,
                    access: mount.access,
                    identity: mount.identity,
                }),
                None if mount.optional
                    || mount.cache
                    || mount.identity.is_some()
                    || mount.fixed_root => {}
                None => snapshot.missing.push(mount.host),
            }
        }
        snapshot
    }
}

/// The canonical root of a region, or `None` when it does not resolve.
///
/// A pinned root is not resolved: its captured path is kept, and it counts
/// only while the directory there still has the pinned identity, checked
/// without following a link put in its place. A fixed root is not resolved
/// either: it counts only while it still resolves to itself, so a link put in
/// its place or in place of an ancestor redirects nothing.
pub(crate) fn resolve_root(
    path: &Path,
    identity: Option<RegionIdentity>,
    fixed_root: bool,
) -> Option<PathBuf> {
    match identity {
        Some(identity) => {
            #[cfg(unix)]
            let matches =
                std::fs::symlink_metadata(path).is_ok_and(|metadata| identity.matches(&metadata));
            #[cfg(windows)]
            let matches = windows_security::relative::open_root(path)
                .and_then(|file| identity.matches_file(&file))
                .unwrap_or(false);
            matches.then(|| path.to_owned())
        }
        None if fixed_root => path
            .canonicalize()
            .ok()
            .filter(|real| real == path)
            .map(|_| path.to_owned()),
        None => path.canonicalize().ok(),
    }
}

#[cfg(test)]
mod tests;
