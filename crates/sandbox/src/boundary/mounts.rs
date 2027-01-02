//! One per-command snapshot for shell mounts and host file-tool precedence.

use super::{CacheMount, PathAccess, RegionIdentity, SandboxBoundary};
use std::path::{Path, PathBuf};

pub(crate) const SANDBOX_HOME: &str = "/tmp/home";

#[derive(Debug, Clone)]
pub(crate) struct BoundaryMount {
    pub host: PathBuf,
    pub sandbox: PathBuf,
    pub access: PathAccess,
    pub optional: bool,
    pub host_region: bool,
    #[cfg(unix)]
    pub home_alias: bool,
    pub cache: bool,
    /// Pinned run-start identity of a thread-only directory.
    pub identity: Option<RegionIdentity>,
    /// The tool home a cache lies below, held to its kept identity.
    pub anchor: Option<super::ToolHomeAnchor>,
    /// `host` is the real path found when the plan was made (or the source that
    /// was missing then): it is used verbatim and never resolved again.
    pub fixed_root: bool,
    /// An excluded region: it grants nothing below `host`, and a later region
    /// still wins over it.
    pub excluded: bool,
}

impl BoundaryMount {
    fn direct(path: &Path, access: PathAccess, optional: bool) -> Self {
        Self {
            host: path.into(),
            sandbox: path.into(),
            access,
            optional,
            host_region: true,
            #[cfg(unix)]
            home_alias: false,
            cache: false,
            identity: None,
            anchor: None,
            fixed_root: false,
            excluded: false,
        }
    }

    fn alias(host: &Path, sandbox: &Path, access: PathAccess, optional: bool) -> Self {
        Self {
            sandbox: sandbox.into(),
            host_region: false,
            #[cfg(unix)]
            home_alias: sandbox.starts_with(SANDBOX_HOME),
            ..Self::direct(host, access, optional)
        }
    }

    /// The bubblewrap flag that binds this mount from a descriptor.
    #[cfg(unix)]
    pub fn fd_flag(&self) -> &'static str {
        match self.access {
            PathAccess::ReadOnly => "--ro-bind-fd",
            PathAccess::ReadWrite => "--bind-fd",
        }
    }
}

pub(crate) struct MountPlan {
    pub mounts: Vec<BoundaryMount>,
    /// The project root is read-only because of the live flag, as read for
    /// this plan.
    pub read_only_project: bool,
}

impl SandboxBoundary {
    pub(crate) fn mount_plan(&self, scratch: Option<&Path>, isolate: bool) -> MountPlan {
        self.mount_plan_with(scratch, isolate, self.plan_project_read_only())
    }

    /// One read of the project flag for a plan. A confined boundary is already
    /// read-only everywhere but the scratch.
    pub(crate) fn plan_project_read_only(&self) -> bool {
        !self.scratch_only_writes && self.read_only_project_now()
    }

    /// [`SandboxBoundary::mount_plan`] with the project flag already read, for
    /// a caller that decides more than the mounts from the same read.
    pub(crate) fn mount_plan_with(
        &self,
        scratch: Option<&Path>,
        isolate: bool,
        project_ro: bool,
    ) -> MountPlan {
        use PathAccess::{ReadOnly, ReadWrite};
        // Read LivePaths exactly once: originals, mirrors and cache classification
        // must all describe the same declaration, including during a concurrent set.
        let confined = self.scratch_only_writes;
        let allowed = self
            .allowed
            .as_ref()
            .map(|a| (a.paths.get(), if confined { ReadOnly } else { a.access }));
        let mut mirrors = Vec::new();
        if let (Some(home), Some((paths, access))) = (&self.host_home, &allowed) {
            for path in paths.iter() {
                // Declarations are canonicalized by the host. Do not re-resolve a
                // declaration into a different HOME-relative name at command time.
                if let Ok(relative) = path.strip_prefix(home)
                    && !relative.as_os_str().is_empty()
                {
                    mirrors.push(BoundaryMount::alias(
                        path,
                        &Path::new(SANDBOX_HOME).join(relative),
                        *access,
                        true,
                    ));
                }
            }
        }
        mirrors.sort_by(|a, b| a.sandbox.cmp(&b.sandbox));
        mirrors.dedup_by(|a, b| a.sandbox == b.sandbox);

        let mut caches = self.cache_mounts();
        if isolate
            && let Some(home) = &self.rustup_home
            && home.is_absolute()
        {
            let toolchains = home.join("toolchains");
            caches.insert(
                0,
                CacheMount {
                    host: toolchains.clone(),
                    sandbox: toolchains,
                },
            );
        }
        let mut overlays = Vec::new();
        let mut projections = mirrors.clone();
        let mut early = Vec::new();
        let mut late = Vec::new();
        let homes: Vec<_> = [&self.cargo_home, &self.rustup_home]
            .into_iter()
            .flatten()
            .map(|home| (home.clone(), super::tool_home_anchor(home)))
            .collect();
        for cache in caches {
            // Never resolved by name here: the tool home was resolved once, when it
            // was first declared, and the wrap walks the cache below it without
            // following links, from the home it holds to its kept identity.
            let host = cache.host.clone();
            let Some(anchor) = homes
                .iter()
                .find(|(home, _)| host.starts_with(home))
                .map(|(_, anchor)| anchor.clone())
            else {
                continue;
            };
            let Some(anchor) = anchor else {
                continue;
            };
            // Destination coverage replaces the automatic mount. Canonical
            // source coverage alone must retain its different Cargo/Rustup alias.
            let covered = mirrors
                .iter()
                .any(|m| cache.sandbox.starts_with(&m.sandbox))
                || (cache.host == cache.sandbox
                    && allowed.as_ref().is_some_and(|(paths, _)| {
                        paths.iter().any(|p| cache.sandbox.starts_with(p))
                    }));
            if covered {
                continue;
            }
            let source_cover = mirrors.iter().find(|m| host.starts_with(&m.host));
            let source_children: Vec<_> = mirrors
                .iter()
                .filter(|m| m.host.starts_with(&host))
                .collect();
            let ancestor = mirrors
                .iter()
                .any(|m| m.sandbox.starts_with(&cache.sandbox))
                || !source_children.is_empty()
                || (cache.host == cache.sandbox
                    && allowed.as_ref().is_some_and(|(paths, _)| {
                        paths.iter().any(|p| p.starts_with(&cache.sandbox))
                    }));
            let access = source_cover.map_or(ReadOnly, |m| m.access);
            // The access was chosen for this very `host`; resolving it again
            // could follow a link put there since to a place it was not chosen for.
            let mount = BoundaryMount {
                host: host.clone(),
                sandbox: cache.sandbox.clone(),
                access,
                cache: true,
                anchor: anchor.clone(),
                fixed_root: !mirrors.is_empty(),
                #[cfg(unix)]
                home_alias: source_cover.is_some() && cache.sandbox.starts_with(SANDBOX_HOME),
                ..BoundaryMount::direct(&cache.host, ReadOnly, false)
            };
            if source_cover.is_some() {
                // Part of the cache family: omitted with the cache when its source is absent.
                projections.push(BoundaryMount {
                    fixed_root: mount.fixed_root,
                    cache: true,
                    anchor: anchor.clone(),
                    ..BoundaryMount::alias(&host, &cache.sandbox, access, true)
                });
                early.push(mount);
            } else if ancestor {
                early.push(mount);
                for child in source_children {
                    let relative = child.host.strip_prefix(&host).expect("cache descendant");
                    let alias = BoundaryMount::alias(
                        &child.host,
                        &cache.sandbox.join(relative),
                        child.access,
                        true,
                    );
                    overlays.push(alias.clone());
                    projections.push(alias);
                }
            } else {
                late.push(mount);
            }
        }
        overlays.retain(|alias| !shadowed_by_explicit(alias, &mirrors));
        projections.retain(|alias| !shadowed_by_explicit(alias, &mirrors));
        sort_aliases(&mut overlays);
        sort_aliases(&mut projections);

        let mut mounts: Vec<_> = self
            .system
            .iter()
            .map(|p| BoundaryMount {
                fixed_root: self.system_fixed,
                ..BoundaryMount::direct(p, ReadOnly, true)
            })
            .collect();
        mounts.extend(self.excluded.iter().map(|p| BoundaryMount {
            fixed_root: self.system_fixed,
            excluded: true,
            ..BoundaryMount::direct(p, ReadOnly, true)
        }));
        if let Some(scratch) = scratch {
            mounts.push(BoundaryMount {
                #[cfg(unix)]
                home_alias: false,
                ..BoundaryMount::alias(scratch, Path::new("/tmp"), ReadWrite, false)
            });
        }
        mounts.extend(early);
        if let Some((paths, access)) = &allowed {
            mounts.extend(
                paths
                    .iter()
                    .map(|p| BoundaryMount::direct(p, *access, true)),
            );
        }
        mounts.extend(overlays);
        // Explicit HOME paths own their identity, even when a different host
        // cache happens to map a descendant onto the same virtual subtree.
        mounts.extend(mirrors.iter().cloned());
        if let Some(scratch) = scratch {
            append_region(
                &mut mounts,
                &projections,
                &mirrors,
                scratch,
                ReadWrite,
                false,
            );
        }
        for path in &self.read_only {
            append_region(&mut mounts, &projections, &mirrors, path, ReadOnly, true);
        }
        for directory in self.current_thread_read_directories() {
            let first = mounts.len();
            append_region(
                &mut mounts,
                &projections,
                &mirrors,
                directory.path(),
                ReadOnly,
                true,
            );
            #[cfg(unix)]
            {
                mounts[first].identity = Some(directory.identity());
            }
            #[cfg(not(unix))]
            let _ = first;
        }
        mounts.extend(late);
        if !confined {
            for path in &self.read_write {
                append_region(&mut mounts, &projections, &mirrors, path, ReadWrite, false);
            }
        }
        // Last, so it wins over every region it overlaps.
        append_region(
            &mut mounts,
            &projections,
            &mirrors,
            &self.workspace_root,
            if confined || project_ro {
                ReadOnly
            } else {
                ReadWrite
            },
            false,
        );
        MountPlan {
            mounts,
            read_only_project: project_ro,
        }
    }
}

fn sort_aliases(aliases: &mut Vec<BoundaryMount>) {
    aliases.sort_by(|a, b| a.sandbox.cmp(&b.sandbox));
    aliases.dedup_by(|a, b| a.sandbox == b.sandbox);
}

// A virtual path below an explicit mirror must continue to name that mirror's
// host subtree, not another allowed directory reached through a cache alias.
fn shadowed_by_explicit(alias: &BoundaryMount, explicit: &[BoundaryMount]) -> bool {
    explicit.iter().any(|mirror| {
        alias
            .sandbox
            .strip_prefix(&mirror.sandbox)
            .is_ok_and(|relative| alias.host != mirror.host.join(relative))
    })
}

fn project(
    mirror: &BoundaryMount,
    path: &Path,
    access: PathAccess,
    optional: bool,
) -> Option<BoundaryMount> {
    if mirror.host.starts_with(path) {
        // The alias binds the mirror's own source, so it keeps that source's fixing
        // and its cache family.
        Some(BoundaryMount {
            fixed_root: mirror.fixed_root,
            cache: mirror.cache,
            anchor: mirror.anchor.clone(),
            ..BoundaryMount::alias(&mirror.host, &mirror.sandbox, access, optional)
        })
    } else {
        path.strip_prefix(&mirror.host).ok().map(|relative| {
            BoundaryMount::alias(path, &mirror.sandbox.join(relative), access, optional)
        })
    }
}

fn append_region(
    mounts: &mut Vec<BoundaryMount>,
    mirrors: &[BoundaryMount],
    explicit: &[BoundaryMount],
    path: &Path,
    access: PathAccess,
    optional: bool,
) {
    mounts.push(BoundaryMount::direct(path, access, optional));
    if mirrors.is_empty() {
        return;
    }
    let canonical = path.canonicalize().unwrap_or_else(|_| path.into());
    // Intersect, never project an entire parent (or its unallowed siblings).
    let mut aliases: Vec<_> = mirrors
        .iter()
        .filter_map(|mirror| project(mirror, &canonical, access, optional))
        .filter(|alias| !shadowed_by_explicit(alias, explicit))
        .collect();
    sort_aliases(&mut aliases);

    // A broad cache projection can cover a differently sourced explicit mirror.
    // Restore that subtree after the projection, replaying the current host
    // precedence rather than resetting it to the declaration's base access.
    // This preserves prior thread/runtime RO children through later RW aliases.
    let mut restored = Vec::new();
    for mirror in explicit.iter().filter(|mirror| {
        aliases.iter().any(|alias| {
            mirror
                .sandbox
                .strip_prefix(&alias.sandbox)
                .is_ok_and(|relative| mirror.host != alias.host.join(relative))
        })
    }) {
        restored.push(mirror.clone());
        for region in mounts
            .iter()
            .filter(|m| m.host_region && (!m.cache || m.host.exists()))
        {
            let host = if region.cache {
                region.host.clone()
            } else {
                region
                    .host
                    .canonicalize()
                    .unwrap_or_else(|_| region.host.clone())
            };
            if let Some(alias) = project(mirror, &host, region.access, region.optional) {
                restored.push(alias);
            }
        }
    }
    mounts.extend(aliases);
    mounts.extend(restored);
}
