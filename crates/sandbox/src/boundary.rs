//! The paths a sandboxed shell can see, shared with direct file tools (ADR 0033).
//!
//! The bwrap mounts and the file-tool path check are both derived from one
//! [`SandboxBoundary`], so a region added for one is never missing from the
//! other. Allowed directories (ADR 0032) join through
//! [`SandboxBoundary::with_allowed`] and are read again on every use, so a
//! declaration reaches running sandboxes from their next command.

mod mounts;
mod snapshot;
mod system;
#[cfg(unix)]
pub(crate) use mounts::BoundaryMount;
pub(crate) use mounts::MountPlan;
#[cfg(target_os = "macos")]
pub(crate) use mounts::SANDBOX_HOME;
#[cfg(unix)]
pub(crate) use snapshot::resolve_root;
pub use snapshot::{BoundarySnapshot, SnapshotRegion};
pub use system::set_homebrew_regions;
pub(crate) use system::{
    SYSTEM_ROOTS_ARE_FIXED, platform_excluded_regions, platform_system_regions,
};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// Automatic cache sharing excludes credentials/config; explicit allowed directories may expose them.
const CARGO_CACHES: [&str; 6] = [
    "registry/index",
    "registry/cache",
    "registry/src",
    "git/db",
    "git/checkouts",
    "bin",
];
const RUSTUP_CACHES: [&str; 2] = ["toolchains", "settings.toml"];

/// Access a region grants without escalation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccess {
    ReadOnly,
    ReadWrite,
}

/// What a region's root must still be when it is opened: the run-start identity
/// of a thread-only read directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    private: bool,
}

impl RegionIdentity {
    /// Whether `metadata`, taken from the opened root, is the pinned directory.
    /// A private directory must also still belong to this user with mode 0700.
    #[cfg(unix)]
    pub(crate) fn matches(&self, metadata: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        metadata.is_dir()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
            && (!self.private
                || (metadata.uid() == rustix::process::geteuid().as_raw()
                    && metadata.mode() & 0o7777 == 0o700))
    }
}

/// One host path inside the boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundaryRegion {
    pub path: PathBuf,
    /// `None` for an excluded region: nothing below it is granted, whatever
    /// an earlier region covering it grants.
    pub access: Option<PathAccess>,
    /// Set for a thread-only directory: opening the region verifies it.
    pub identity: Option<RegionIdentity>,
    /// `path` is already the real path chosen for this region: it is never
    /// resolved again, and covers nothing once it no longer resolves to itself.
    pub fixed_root: bool,
}

/// A list of directories that the host may replace while runs use it.
#[derive(Debug, Clone, Default)]
pub struct LivePaths(Arc<RwLock<Arc<[PathBuf]>>>);

impl LivePaths {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        Self(Arc::new(RwLock::new(paths.into())))
    }

    /// The current list; later [`LivePaths::set`] calls do not change it.
    pub fn get(&self) -> Arc<[PathBuf]> {
        Arc::clone(
            &self
                .0
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub fn set(&self, paths: Vec<PathBuf>) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = paths.into();
    }
}

impl PartialEq for LivePaths {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.get() == other.get()
    }
}

impl Eq for LivePaths {}

/// A flag the host may change while runs use it, with a generation that
/// advances at each change of value, so a change and back is still visible.
#[derive(Debug, Clone, Default)]
pub struct LiveFlag(Arc<AtomicU64>);

/// One read of a [`LiveFlag`]. Two observations are equal only when the value
/// did not change between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlagObservation {
    pub value: bool,
    generation: u64,
}

impl LiveFlag {
    pub fn new(value: bool) -> Self {
        Self(Arc::new(AtomicU64::new(u64::from(value))))
    }

    pub fn get(&self) -> bool {
        self.observe().value
    }

    /// Value (bit 0) and generation (the rest), read together.
    pub fn observe(&self) -> FlagObservation {
        let state = self.0.load(Ordering::SeqCst);
        FlagObservation {
            value: state & 1 == 1,
            generation: state >> 1,
        }
    }

    pub fn set(&self, value: bool) {
        let mut state = self.0.load(Ordering::SeqCst);
        while state & 1 != u64::from(value) {
            let next = (((state >> 1) + 1) << 1) | u64::from(value);
            match self
                .0
                .compare_exchange(state, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(current) => state = current,
            }
        }
    }
}

impl PartialEq for LiveFlag {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.get() == other.get()
    }
}

impl Eq for LiveFlag {}

/// Allowed directories with the access the run's role grants them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedRegions {
    pub paths: LivePaths,
    pub access: PathAccess,
}

/// A read-only build cache mounted at a different path inside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheMount {
    pub host: PathBuf,
    pub sandbox: PathBuf,
}

/// A thread-only read-only directory, pinned to its run-start identity.
/// Revalidation is fail-closed, but is not an FD-pinned open/bind operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadReadDirectory {
    path: PathBuf,
    private: bool,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl ThreadReadDirectory {
    #[cfg(unix)]
    pub fn capture(path: &Path) -> std::io::Result<Self> {
        let path = path.canonicalize()?;
        let metadata = path.metadata()?;
        if !metadata.is_dir() {
            return Err(std::io::Error::other(
                "thread read directory is not a directory",
            ));
        }
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            path,
            private: false,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    /// Refused without reading `path`: its identity cannot be held here, so a directory put in
    /// its place would pass for it. [`capture_private`](Self::capture_private) is refused too.
    #[cfg(not(unix))]
    pub fn capture(_path: &Path) -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "a thread read directory cannot be pinned to its identity on this platform",
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The identity an opened root of this directory must still have.
    #[cfg(unix)]
    pub(crate) fn identity(&self) -> RegionIdentity {
        RegionIdentity {
            device: self.device,
            inode: self.inode,
            private: self.private,
        }
    }

    /// Attachment mounts must retain both their inode and their privacy.
    pub fn capture_private(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = path.symlink_metadata()?;
            if !metadata.is_dir()
                || metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.mode() & 0o7777 != 0o700
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "attachment mount is not a private directory",
                ));
            }
        }
        let mut identity = Self::capture(path)?;
        identity.private = true;
        Ok(identity)
    }

    pub fn is_current(&self) -> bool {
        self.current().is_some()
    }

    /// This directory as it is now: the pinned directory at the spelling the file
    /// system stores for it today, or `None` when it was replaced, moved or changed.
    ///
    /// On macOS a process that may write the parent can change only the case of the
    /// directory's name (Seatbelt allows that rename, ADR 0052), and the real path then
    /// has the new spelling. The directory is still the pinned one at an equivalent
    /// path, so it keeps its read-only region at that spelling instead of dropping
    /// out and leaving a writable parent to cover it.
    pub fn current(&self) -> Option<Self> {
        let current = if self.private {
            Self::capture_private(&self.path)
        } else {
            Self::capture(&self.path)
        }
        .ok()?;
        if current == *self {
            return Some(current);
        }
        #[cfg(target_os = "macos")]
        if current.private == self.private
            && current.device == self.device
            && current.inode == self.inode
            && same_place(&self.path, &current.path)
        {
            return Some(current);
        }
        None
    }
}

/// Whether `pinned` and the real path `current` name the same directory entry by
/// entry: as many components, and each prefix of `pinned` is the very directory at
/// that prefix of `current`, with no link in either. Only the spelling of a name
/// may differ, as it can on a case- or normalization-insensitive volume.
#[cfg(target_os = "macos")]
fn same_place(pinned: &Path, current: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let entry = |path: &Path| {
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|metadata| !metadata.file_type().is_symlink())
            .map(|metadata| (metadata.dev(), metadata.ino()))
    };
    pinned.components().count() == current.components().count()
        && pinned
            .ancestors()
            .zip(current.ancestors())
            .all(|(a, b)| matches!((entry(a), entry(b)), (Some(a), Some(b)) if a == b))
}

/// Read-write and read-only host paths of one run's sandbox.
#[derive(Debug, Clone)]
pub struct SandboxBoundary {
    pub(crate) workspace_root: PathBuf,
    pub(crate) system: Vec<PathBuf>,
    /// See [`SYSTEM_ROOTS_ARE_FIXED`].
    pub(crate) system_fixed: bool,
    /// Paths below the system regions that grant nothing, right after them.
    pub(crate) excluded: Vec<PathBuf>,
    pub(crate) allowed: Option<AllowedRegions>,
    pub(crate) read_only: Vec<PathBuf>,
    pub(crate) thread_read_only: Vec<ThreadReadDirectory>,
    pub(crate) read_write: Vec<PathBuf>,
    pub(crate) cargo_home: Option<PathBuf>,
    pub(crate) rustup_home: Option<PathBuf>,
    pub(crate) scratch: Option<PathBuf>,
    /// See [`SandboxBoundary::scratch_only_writes`].
    pub(crate) scratch_only_writes: bool,
    /// See [`SandboxBoundary::with_read_only_project`].
    pub(crate) read_only_project: Option<LiveFlag>,
    pub(crate) host_home: Option<PathBuf>,
}

impl SandboxBoundary {
    /// The project root plus this platform's read-only system regions and build caches.
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            system: platform_system_regions(),
            system_fixed: SYSTEM_ROOTS_ARE_FIXED,
            excluded: platform_excluded_regions(),
            allowed: None,
            read_only: Vec::new(),
            thread_read_only: Vec::new(),
            read_write: Vec::new(),
            cargo_home: tool_home("CARGO_HOME", ".cargo").map(|home| declare_tool_home(&home)),
            rustup_home: tool_home("RUSTUP_HOME", ".rustup").map(|home| declare_tool_home(&home)),
            scratch: None,
            scratch_only_writes: false,
            read_only_project: None,
            host_home: canonical_home(std::env::var_os("HOME").as_deref().map(Path::new)),
        }
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn scratch(&self) -> Option<&Path> {
        self.scratch.as_deref()
    }

    #[must_use]
    pub fn read_only(mut self, path: impl Into<PathBuf>) -> Self {
        self.read_only.push(path.into());
        self
    }

    /// Thread roots must still have the run-start identity at each use.
    /// Ordinary RO binds and project allowed directories retain their semantics.
    #[must_use]
    pub fn with_thread_read_directory(mut self, directory: ThreadReadDirectory) -> Self {
        self.thread_read_only.push(directory);
        self
    }

    pub(crate) fn current_thread_read_directories(
        &self,
    ) -> impl Iterator<Item = ThreadReadDirectory> + '_ {
        self.thread_read_only
            .iter()
            .filter_map(ThreadReadDirectory::current)
    }

    #[must_use]
    pub fn read_write(mut self, path: impl Into<PathBuf>) -> Self {
        self.read_write.push(path.into());
        self
    }

    /// Allowed directories, read at each use with one access for all of them.
    #[must_use]
    pub fn with_allowed(mut self, paths: LivePaths, access: PathAccess) -> Self {
        self.allowed = Some(AllowedRegions { paths, access });
        self
    }

    pub fn allowed(&self) -> Option<&AllowedRegions> {
        self.allowed.as_ref()
    }

    /// The thread's `TMPDIR`, read-write at its host path.
    #[must_use]
    pub fn with_scratch(mut self, path: impl Into<PathBuf>) -> Self {
        self.scratch = Some(path.into());
        self
    }

    /// Make the scratch the only writable region: the project root (with its `.git`)
    /// and the allowed directories are mounted read-only, and `read_write` binds are
    /// ignored. The project root is the last mount, so wherever it overlaps another
    /// region the read-only mount wins, for the shell and for file tools alike.
    #[must_use]
    pub const fn scratch_only_writes(mut self) -> Self {
        self.scratch_only_writes = true;
        self
    }

    pub const fn is_scratch_only_writes(&self) -> bool {
        self.scratch_only_writes
    }

    /// While `flag` is on, the project root (with its `.git`) is mounted
    /// read-only; every other region keeps its access. The flag is read again
    /// at each use, so a change reaches the next command and file-tool call.
    #[must_use]
    pub fn with_read_only_project(mut self, flag: LiveFlag) -> Self {
        self.read_only_project = Some(flag);
        self
    }

    /// The flag given to [`SandboxBoundary::with_read_only_project`].
    pub fn read_only_project_flag(&self) -> Option<&LiveFlag> {
        self.read_only_project.as_ref()
    }

    pub fn read_only_project_now(&self) -> bool {
        self.read_only_project.as_ref().is_some_and(LiveFlag::get)
    }

    #[must_use]
    pub fn cargo_cache(mut self, path: impl Into<PathBuf>) -> Self {
        self.cargo_home = Some(declare_tool_home(&path.into()));
        self
    }

    /// Disable automatic Cargo / rustup cache sharing, for example when only
    /// running a prebuilt program. Explicit allowed directories still apply.
    #[must_use]
    pub fn without_tool_caches(mut self) -> Self {
        self.cargo_home = None;
        self.rustup_home = None;
        self
    }

    /// Host Cargo / rustup cache paths with their in-sandbox destinations.
    pub fn cache_mounts(&self) -> Vec<CacheMount> {
        let mut mounts = Vec::new();
        if let Some(home) = &self.cargo_home {
            mounts.extend(CARGO_CACHES.iter().map(|relative| CacheMount {
                host: home.join(relative),
                sandbox: Path::new("/tmp/home/.cargo").join(relative),
            }));
        }
        if let Some(home) = &self.rustup_home {
            mounts.extend(RUSTUP_CACHES.iter().map(|relative| CacheMount {
                host: home.join(relative),
                sandbox: Path::new("/tmp/home/.rustup").join(relative),
            }));
        }
        mounts
    }

    /// Host regions in the same precedence order as the shell mount plan.
    /// HOME aliases are shell-only and grant no new host file-tool paths.
    pub fn regions(&self) -> Vec<BoundaryRegion> {
        self.mount_plan(self.scratch(), false)
            .mounts
            .into_iter()
            .filter(|mount| mount.host_region)
            .map(|mount| BoundaryRegion {
                access: (!mount.excluded).then_some(mount.access),
                path: mount.host,
                identity: mount.identity,
                fixed_root: mount.fixed_root,
            })
            .collect()
    }

    /// The access this boundary grants at the canonical `path`; `None` outside it.
    /// Like bwrap, the last mounted region covering it decides; a region whose
    /// path does not resolve covers nothing. See [`SandboxBoundary::snapshot`].
    pub fn access(&self, path: &Path) -> Option<PathAccess> {
        self.snapshot().access(path)
    }
}

fn canonical_home(home: Option<&Path>) -> Option<PathBuf> {
    let home = home
        .filter(|path| path.is_absolute())?
        .canonicalize()
        .ok()?;
    (home.parent().is_some() && home.is_dir()).then_some(home)
}

/// A tool home as this process first resolved it on the host: the first
/// declaration of a path resolves it, and every later one, for every boundary,
/// reuses that result instead of resolving again. A tool home may sit under a
/// directory the sandbox can write, so a later resolution could follow a link
/// the command put there.
fn declare_tool_home(declared: &Path) -> PathBuf {
    static RESOLVED: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, PathBuf>>,
    > = std::sync::LazyLock::new(Default::default);
    RESOLVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(declared.to_owned())
        .or_insert_with(|| resolve_declared(declared))
        .clone()
}

/// The identity a resolved tool home is held to: kept from the first time this
/// process saw it as a directory, and reused for every later plan.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolHomeAnchor {
    pub path: PathBuf,
    pub device: u64,
    pub inode: u64,
}

/// No tool home has an identity that can be kept here.
#[cfg(not(unix))]
#[derive(Debug, Clone)]
pub(crate) enum ToolHomeAnchor {}

/// What a plan may do with the caches below the resolved tool `home`: anchor
/// them to its kept identity (`Some(Some(_))`), take them as absent while the
/// home is absent (`Some(None)`), or leave them out (`None`) because the home is
/// something other than a directory and has no kept identity. A home that no
/// longer matches its kept identity is caught when the wrap opens it.
#[cfg(unix)]
pub(crate) fn tool_home_anchor(home: &Path) -> Option<Option<ToolHomeAnchor>> {
    use std::os::unix::fs::MetadataExt;
    static KEPT: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, (u64, u64)>>,
    > = std::sync::LazyLock::new(Default::default);
    let mut kept = KEPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let identity = match kept.get(home) {
        Some(identity) => *identity,
        None => match std::fs::symlink_metadata(home) {
            Ok(metadata) if metadata.is_dir() => {
                let identity = (metadata.dev(), metadata.ino());
                kept.insert(home.to_owned(), identity);
                identity
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(None),
            _ => return None,
        },
    };
    Some(Some(ToolHomeAnchor {
        path: home.to_owned(),
        device: identity.0,
        inode: identity.1,
    }))
}

/// A cache is mounted only below a home held to its identity, so none is mounted here.
#[cfg(not(unix))]
pub(crate) fn tool_home_anchor(_home: &Path) -> Option<Option<ToolHomeAnchor>> {
    None
}

fn resolve_declared(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|ancestor| {
            Some(
                ancestor
                    .canonicalize()
                    .ok()?
                    .join(path.strip_prefix(ancestor).ok()?),
            )
        })
        .unwrap_or_else(|| path.into())
}

fn tool_home(variable: &str, default: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(default)))
}

#[cfg(all(test, unix))]
mod home_tests;

#[cfg(all(test, not(unix)))]
mod unpinned_tests {
    use super::*;

    // Given: a real directory / When: it is captured, plainly and as private / Then: both are
    // refused, so no thread region is ever admitted without a verified identity.
    #[test]
    fn a_thread_read_directory_cannot_be_captured() {
        let temp = tempfile::tempdir().unwrap();
        for captured in [
            ThreadReadDirectory::capture(temp.path()),
            ThreadReadDirectory::capture_private(temp.path()),
        ] {
            assert_eq!(
                captured.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn without_tool_caches_mounts_no_cargo_or_rustup_path() {
        let boundary =
            SandboxBoundary::new(PathBuf::from("/project")).cargo_cache("/home/u/.cargo");
        assert!(!boundary.cache_mounts().is_empty());
        assert!(boundary.without_tool_caches().cache_mounts().is_empty());
    }

    #[test]
    fn regions_list_every_mount_by_host_path_in_mount_order() {
        // Given: a boundary with every kind of region.
        let boundary = SandboxBoundary::new(PathBuf::from("/project"))
            .cargo_cache("/evorch-absent/u/.cargo")
            .read_only("/var/tmp/out")
            .read_write("/srv/rw")
            .with_scratch("/var/tmp/scratch/t-1");
        let boundary = SandboxBoundary {
            rustup_home: Some(PathBuf::from("/home/u/.rustup")),
            ..boundary
        };

        // When: the regions are listed.
        let regions = boundary.regions();

        // Then: caches appear by host path, and the project root comes last.
        let listed = |access| {
            regions
                .iter()
                .filter(|region| region.access == Some(access))
                .map(|region| region.path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            listed(PathAccess::ReadWrite),
            ["/var/tmp/scratch/t-1", "/srv/rw", "/project"]
        );
        let read_only = listed(PathAccess::ReadOnly);
        let system = platform_system_regions();
        assert!(!system.is_empty());
        for path in &system {
            let path = path.to_str().unwrap();
            assert!(read_only.iter().any(|listed| listed == path), "{path}");
        }
        for path in [
            "/var/tmp/out",
            "/evorch-absent/u/.cargo/registry/src",
            "/evorch-absent/u/.cargo/git/checkouts",
            "/evorch-absent/u/.cargo/bin",
            "/home/u/.rustup/toolchains",
        ] {
            assert!(read_only.iter().any(|listed| listed == path), "{path}");
        }
        assert!(!read_only.iter().any(|path| path.starts_with("/tmp/home")));
        assert!(
            !read_only
                .iter()
                .any(|path| path == "/evorch-absent/u/.cargo")
        );
        assert_eq!(regions.last().unwrap().path, Path::new("/project"));
    }

    // Given: a read-only system prefix with an excluded directory inside it, and an allowed
    // directory declared inside the excluded one / When: the regions, the snapshot and the
    // file-tool selection are taken / Then: the exclusion comes right after the system regions with
    // no access, grants nothing below it, and the allowed directory still wins below its root.
    #[test]
    fn an_excluded_system_path_grants_nothing_until_a_later_region() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let prefix = root.join("brew");
        let data = prefix.join("var");
        let declared = data.join("project");
        std::fs::create_dir_all(&declared).unwrap();
        let mut boundary = SandboxBoundary::new(root.join("workspace"))
            .without_tool_caches()
            .with_allowed(LivePaths::new(vec![declared.clone()]), PathAccess::ReadOnly);
        boundary.system = vec![prefix.clone()];
        boundary.system_fixed = true;
        boundary.excluded = vec![data.clone()];
        let regions = boundary.regions();
        assert_eq!(regions[0].path, prefix);
        assert_eq!(regions[0].access, Some(PathAccess::ReadOnly));
        assert_eq!(regions[1].path, data);
        assert_eq!(regions[1].access, None);
        let snapshot = boundary.snapshot();
        let selected = crate::pinned::ResolvedRegions::from_snapshot(&snapshot);
        for (path, expected) in [
            (prefix.join("bin/tool"), Some(PathAccess::ReadOnly)),
            (data.join("db/secret"), None),
            (declared.join("file"), Some(PathAccess::ReadOnly)),
        ] {
            assert_eq!(snapshot.access(&path), expected, "{}", path.display());
            assert_eq!(
                selected.select(&path).and_then(|s| s.access()),
                expected,
                "{}",
                path.display()
            );
        }
    }

    // Given: a read-only system prefix whose excluded directory does not exist yet / When: the
    // snapshot is taken and the directory appears afterwards / Then: the exclusion is still in the
    // snapshot, so the new directory is not readable through the prefix.
    #[test]
    fn an_excluded_path_that_appears_after_the_snapshot_stays_excluded() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let prefix = root.join("brew");
        let data = prefix.join("var");
        std::fs::create_dir_all(&prefix).unwrap();
        let mut boundary = SandboxBoundary::new(root.join("workspace")).without_tool_caches();
        boundary.system = vec![prefix.clone()];
        boundary.system_fixed = true;
        boundary.excluded = vec![data.clone()];
        let snapshot = boundary.snapshot();
        std::fs::create_dir(&data).unwrap();
        assert_eq!(snapshot.access(&data.join("db")), None);
        assert_eq!(
            snapshot.access(&prefix.join("bin/tool")),
            Some(PathAccess::ReadOnly)
        );
    }

    // Given: allowed directories shared with the host, one of them a parent of the runtime's paths
    // When: the host replaces the list after the boundary was built
    // Then: regions list the current directories right after the system paths, before the
    // scratch, output, caches and project root that must win over them
    #[test]
    fn allowed_directories_are_read_live_and_precede_runtime_regions() {
        let allowed = LivePaths::new(vec![PathBuf::from("/var")]);
        let boundary = SandboxBoundary::new(PathBuf::from("/var/project"))
            .with_allowed(allowed.clone(), PathAccess::ReadWrite)
            .read_only("/var/tmp/out")
            .with_scratch("/var/tmp/scratch/t-1");
        let index = |regions: &[BoundaryRegion], path: &str| {
            regions
                .iter()
                .position(|region| region.path == Path::new(path))
                .unwrap_or_else(|| panic!("{path} is not listed"))
        };
        let regions = boundary.regions();
        let allowed_at = index(&regions, "/var");
        assert_eq!(regions[allowed_at].access, Some(PathAccess::ReadWrite));
        let last_system = platform_system_regions().pop().unwrap();
        assert!(index(&regions, last_system.to_str().unwrap()) < allowed_at);
        for later in ["/var/tmp/scratch/t-1", "/var/tmp/out", "/var/project"] {
            assert!(allowed_at < index(&regions, later), "{later}");
        }

        allowed.set(vec![PathBuf::from("/srv/reference")]);

        let regions = boundary.regions();
        assert!(
            !regions
                .iter()
                .any(|region| region.path == Path::new("/var"))
        );
        assert_eq!(
            regions[index(&regions, "/srv/reference")].access,
            Some(PathAccess::ReadWrite)
        );
    }

    // Given: an allowed directory mounted read-write with a read-only bind inside it, and
    //        a project root that does not exist
    // When: asking what the boundary grants inside, beside and outside them
    // Then: the last mounted region covering a path that resolves decides, like bwrap
    #[test]
    fn the_last_mounted_region_covering_a_path_decides_its_access() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().canonicalize().unwrap();
        let locked = shared.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let boundary = SandboxBoundary::new(shared.join("missing"))
            .with_allowed(LivePaths::new(vec![shared.clone()]), PathAccess::ReadWrite)
            .read_only(&locked);
        for (path, access) in [
            (shared.join("a.txt"), Some(PathAccess::ReadWrite)),
            (locked.join("a.txt"), Some(PathAccess::ReadOnly)),
            (shared.join("missing/a.txt"), Some(PathAccess::ReadWrite)),
            (PathBuf::from("/evorch-missing/a.txt"), None),
        ] {
            assert_eq!(boundary.access(&path), access, "{}", path.display());
        }
    }
}

#[cfg(all(test, unix))]
mod thread_identity_tests {
    use super::*;

    // Given: a thread read-only directory inside a writable allowed directory / When: only the
    // case of its name changes, so its real path has the new spelling / Then: fresh snapshots keep
    // it read-only at that spelling (shell and file tools alike), and a directory put in its place
    // is still not taken for it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_case_only_rename_keeps_the_pinned_directory_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap().join("Allowed");
        let pinned = parent.join("Locked");
        std::fs::create_dir_all(&pinned).unwrap();
        std::fs::write(pinned.join("f"), b"x").unwrap();
        let boundary = SandboxBoundary::new("/project".into())
            .with_allowed(LivePaths::new(vec![parent.clone()]), PathAccess::ReadWrite)
            .with_thread_read_directory(ThreadReadDirectory::capture(&pinned).unwrap());
        assert_eq!(
            boundary.access(&pinned.join("f")),
            Some(PathAccess::ReadOnly)
        );

        let renamed = parent.join("LOCKED");
        std::fs::rename(&pinned, &renamed).unwrap();
        assert_eq!(renamed.join("f").canonicalize().unwrap(), renamed.join("f"));
        let snapshot = boundary.snapshot();
        assert!(snapshot.regions().iter().any(|r| r.root == renamed
            && r.access == Some(PathAccess::ReadOnly)
            && r.identity.is_some()));
        assert_eq!(
            snapshot.access(&renamed.join("f")),
            Some(PathAccess::ReadOnly)
        );
        assert_eq!(
            boundary.access(&renamed.join("f")),
            Some(PathAccess::ReadOnly)
        );

        std::fs::rename(&renamed, parent.join("moved")).unwrap();
        std::fs::create_dir(&renamed).unwrap();
        assert!(
            !boundary
                .snapshot()
                .regions()
                .iter()
                .any(|r| r.identity.is_some())
        );
        std::fs::remove_dir(&renamed).unwrap();
        std::os::unix::fs::symlink(parent.join("moved"), parent.join("locked")).unwrap();
        assert!(
            !boundary
                .snapshot()
                .regions()
                .iter()
                .any(|r| r.identity.is_some())
        );
    }

    #[test]
    fn only_thread_ro_regions_are_identity_checked() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("root");
        let target = base.join("target");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&target).unwrap();
        let identity = ThreadReadDirectory::capture(&root).unwrap();
        let thread = SandboxBoundary::new("/project".into()).with_thread_read_directory(identity);
        let ordinary = SandboxBoundary::new("/project".into()).read_only(&root);
        let allowed = SandboxBoundary::new("/project".into())
            .with_allowed(LivePaths::new(vec![root.clone()]), PathAccess::ReadWrite);
        assert!(thread.regions().iter().any(|r| r.path == root));
        std::fs::rename(&root, temp.path().join("old")).unwrap();
        std::os::unix::fs::symlink(&target, &root).unwrap();
        assert!(!thread.regions().iter().any(|r| r.path == root));
        assert!(ordinary.regions().iter().any(|r| r.path == root));
        assert!(
            allowed
                .regions()
                .iter()
                .any(|r| r.path == root && r.access == Some(PathAccess::ReadWrite))
        );
    }
}
