use super::*;
use crate::boundary::{LivePaths, ThreadReadDirectory};
use crate::pinned::ResolvedRegions;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
#[cfg(windows)]
use std::os::windows::fs::symlink_dir as symlink;

struct Layout {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Layout {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("project")).unwrap();
        Self { _dir: dir, root }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn boundary(&self) -> SandboxBoundary {
        SandboxBoundary::new(self.root.join("project")).without_tool_caches()
    }
}

fn create_private(path: &Path) {
    #[cfg(unix)]
    {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(windows)]
    windows_security::create_private(path).unwrap();
}

fn private_dir(layout: &Layout, name: &str) -> PathBuf {
    let path = layout.root.join(name);
    create_private(&path);
    fs::write(path.join("file"), "pinned").unwrap();
    path
}

fn open_through(snapshot: &BoundarySnapshot, location: &Path) -> std::io::Result<()> {
    ResolvedRegions::from_snapshot(snapshot)
        .select(location)
        .expect("absolute location")
        .open()
        .map(drop)
}

#[derive(Debug, Clone, Copy)]
enum Change {
    Permission,
    ReplacedRoot,
    SymlinkSubstitution,
}

impl Change {
    const ALL: [Self; 3] = [
        Self::Permission,
        Self::ReplacedRoot,
        Self::SymlinkSubstitution,
    ];

    fn apply(self, layout: &Layout, pinned: &Path) -> bool {
        match self {
            Self::Permission => {
                #[cfg(unix)]
                fs::set_permissions(pinned, fs::Permissions::from_mode(0o755)).unwrap();
                #[cfg(windows)]
                {
                    // Add a second trustee to this disposable fixture without
                    // changing its identity or granting other users access.
                    let acl = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                        .join(r"System32\icacls.exe");
                    let path = layout._dir.path().join(pinned.file_name().unwrap());
                    assert!(
                        std::process::Command::new(acl)
                            .arg(path)
                            .args(["/grant", "*S-1-5-18:(RX)"])
                            .status()
                            .unwrap()
                            .success()
                    );
                }
            }
            Self::ReplacedRoot => {
                fs::rename(pinned, layout.root.join("moved")).unwrap();
                create_private(pinned);
                fs::write(pinned.join("file"), "replacement").unwrap();
            }
            Self::SymlinkSubstitution => {
                let other = private_dir(layout, "other");
                fs::rename(pinned, layout.root.join("moved")).unwrap();
                return link(&other, pinned);
            }
        }
        true
    }
}

// Windows developer mode or the link privilege is needed for this one control.
fn link(target: &Path, name: &Path) -> bool {
    if let Err(error) = symlink(target, name) {
        #[cfg(windows)]
        if error.raw_os_error() == Some(1314) {
            eprintln!("Directory link fixture requires link creation privileges");
            return false;
        }
        panic!("cannot create link fixture: {error}");
    }
    true
}

// Given: a private thread directory pinned at run start / When: its permission changes, its root
// is replaced, or a symlink is put in its place, between two snapshots / Then: the earlier
// snapshot admitted it, and the later one leaves it out instead of resolving another directory.
#[test]
fn a_changed_thread_directory_is_left_out_of_the_next_snapshot() {
    for change in Change::ALL {
        let layout = Layout::new();
        let pinned = private_dir(&layout, "thread");
        let boundary = layout
            .boundary()
            .with_thread_read_directory(ThreadReadDirectory::capture_private(&pinned).unwrap());
        let before = boundary.snapshot();
        assert_eq!(
            before.access(&pinned.join("file")),
            Some(PathAccess::ReadOnly)
        );

        if !change.apply(&layout, &pinned) {
            continue;
        }

        let after = boundary.snapshot();
        assert!(
            !after.regions().iter().any(|region| region.root == pinned),
            "{change:?}"
        );
        assert_eq!(after.access(&pinned.join("file")), None, "{change:?}");
        assert!(after.missing_required().is_empty(), "{change:?}");
    }
}

// Given: a snapshot taken while the thread directory was the pinned one / When: the directory
// changes afterwards / Then: the snapshot still names the pinned root, not what is there now, and
// opening below it is refused.
#[test]
fn a_thread_directory_changed_after_a_snapshot_cannot_be_opened_through_it() {
    for change in Change::ALL {
        let layout = Layout::new();
        let pinned = private_dir(&layout, "thread");
        let boundary = layout
            .boundary()
            .with_thread_read_directory(ThreadReadDirectory::capture_private(&pinned).unwrap());
        let snapshot = boundary.snapshot();
        open_through(&snapshot, &pinned.join("file")).expect("the pinned directory opens");

        if !change.apply(&layout, &pinned) {
            continue;
        }

        let region = snapshot
            .regions()
            .iter()
            .find(|region| region.identity.is_some())
            .expect("the snapshot keeps its region");
        assert_eq!(region.root, pinned, "{change:?}");
        assert!(
            open_through(&snapshot, &pinned.join("file")).is_err(),
            "{change:?}"
        );
    }
}

// Given: an allowed directory / When: the declaration changes and the old root is replaced by a
// symlink after a snapshot was taken / Then: that snapshot keeps the roots it resolved, and only
// a new snapshot sees the new declaration.
#[test]
fn a_snapshot_reads_the_declaration_once_and_never_resolves_again() {
    let layout = Layout::new();
    let allowed = layout.dir("allowed");
    let other = layout.dir("other");
    let later = layout.dir("later");
    let paths = LivePaths::new(vec![allowed.clone()]);
    let boundary = layout
        .boundary()
        .with_allowed(paths.clone(), PathAccess::ReadWrite);
    let snapshot = boundary.snapshot();

    paths.set(vec![later.clone()]);
    fs::rename(&allowed, layout.root.join("moved")).unwrap();
    if !link(&other, &allowed) {
        fs::create_dir(&allowed).unwrap();
    }

    assert_eq!(
        snapshot.access(&allowed.join("x")),
        Some(PathAccess::ReadWrite)
    );
    assert_eq!(snapshot.access(&other.join("x")), None);
    assert_eq!(snapshot.access(&later.join("x")), None);
    let current = boundary.snapshot();
    assert_eq!(
        current.access(&later.join("x")),
        Some(PathAccess::ReadWrite)
    );
    assert_eq!(current.access(&allowed.join("x")), None);
}

// Given: automatic Cargo and rustup caches that are absent, empty, or partly populated / When: a
// snapshot is taken / Then: it is complete, and lists only the cache directories that exist.
#[test]
fn missing_automatic_caches_are_skipped() {
    let layout = Layout::new();
    let empty = layout.dir("empty-cargo");
    let partial = layout.dir("partial-cargo");
    fs::create_dir_all(partial.join("registry/src")).unwrap();
    for (cargo, expected) in [
        (layout.root.join("absent-cargo"), vec![]),
        (empty, vec![]),
        (partial.clone(), vec![partial.join("registry/src")]),
    ] {
        let boundary = SandboxBoundary {
            rustup_home: Some(layout.root.join("absent-rustup")),
            ..layout.boundary().cargo_cache(&cargo)
        };
        let snapshot = boundary.snapshot();
        snapshot
            .require_complete()
            .expect("caches are never required");
        let listed: Vec<_> = snapshot
            .regions()
            .iter()
            .filter(|region| region.root.starts_with(&cargo))
            .map(|region| region.root.clone())
            .collect();
        assert_eq!(listed, expected, "{}", cargo.display());
        let rustup = layout.root.join("absent-rustup");
        assert!(
            !snapshot
                .regions()
                .iter()
                .any(|region| region.root.starts_with(&rustup))
        );
    }
}

// Given: missing optional regions (a read-only bind, an allowed directory) and missing required
// roots (the project root, the scratch, a read-write region) / When: a snapshot is taken / Then:
// the optional ones are skipped, every required one is reported, and launching is refused.
#[test]
fn missing_optional_regions_are_skipped_and_required_roots_are_reported() {
    let layout = Layout::new();
    let gone = |name: &str| layout.root.join(name);
    let optional = layout
        .boundary()
        .read_only(gone("ro"))
        .with_allowed(LivePaths::new(vec![gone("allowed")]), PathAccess::ReadWrite);
    let snapshot = optional.snapshot();
    assert!(snapshot.missing_required().is_empty());
    snapshot.require_complete().unwrap();

    let required = SandboxBoundary::new(gone("missing-project"))
        .without_tool_caches()
        .with_scratch(gone("scratch"))
        .read_write(gone("rw"));
    let snapshot = required.snapshot();
    let mut missing = snapshot.missing_required().to_vec();
    missing.sort();
    assert_eq!(
        missing,
        [gone("missing-project"), gone("rw"), gone("scratch")]
    );
    let error = snapshot.require_complete().unwrap_err();
    assert!(matches!(error, SandboxError::InvalidSpec { .. }), "{error}");
}

// Given: regions that overlap / When: a snapshot is taken / Then: its regions keep the mount
// order, so the project root comes last and decides the access where it overlaps.
#[test]
fn snapshot_regions_keep_the_mount_order() {
    let layout = Layout::new();
    let project = layout.root.join("project");
    let boundary = layout
        .boundary()
        .with_allowed(
            LivePaths::new(vec![layout.root.clone()]),
            PathAccess::ReadOnly,
        )
        .read_only(&project);
    let snapshot = boundary.snapshot();
    assert_eq!(snapshot.regions().last().unwrap().root, project);
    assert_eq!(
        snapshot.access(&project.join("x")),
        Some(PathAccess::ReadWrite)
    );
    assert_eq!(
        snapshot.access(&layout.root.join("x")),
        Some(PathAccess::ReadOnly)
    );
    let roots: Vec<_> = boundary
        .regions()
        .iter()
        .filter_map(|region| region.path.canonicalize().ok())
        .collect();
    let snapshot_roots: Vec<_> = snapshot
        .regions()
        .iter()
        .map(|region| region.root.clone())
        .collect();
    assert_eq!(snapshot_roots, roots);
}

fn redirect(path: &Path, target: &Path, layout: &Layout) -> bool {
    fs::rename(path, layout.root.join("moved")).unwrap();
    link(target, path)
}

// Given: a fixed system root accepted as a developer directory / When: it, or the bundle above
// it, is swapped for a link to HOME before a later snapshot / Then: neither the snapshot nor a
// fresh resolution of the regions (the upload path) makes HOME readable.
#[test]
fn a_fixed_system_root_redirected_later_covers_nothing() {
    for swap_bundle in [false, true] {
        let layout = Layout::new();
        let home = layout.dir("home");
        fs::write(home.join("secret"), "").unwrap();
        let developer = layout.dir("Xcode.app/Contents/Developer");
        let boundary = SandboxBoundary {
            system: vec![developer.clone()],
            system_fixed: true,
            ..layout.boundary()
        };
        let before = boundary.snapshot();
        assert_eq!(
            before.access(&developer.join("usr")),
            Some(PathAccess::ReadOnly)
        );

        if swap_bundle {
            let fake = layout.dir("fake.app/Contents");
            if !link(&home, &fake.join("Developer")) {
                return;
            }
            if !redirect(
                &layout.root.join("Xcode.app"),
                &layout.root.join("fake.app"),
                &layout,
            ) {
                return;
            }
        } else if !redirect(&developer, &home, &layout) {
            return;
        }

        let after = boundary.snapshot();
        assert_eq!(
            after.access(&home.join("secret")),
            None,
            "bundle {swap_bundle}"
        );
        assert!(
            !after
                .regions()
                .iter()
                .any(|region| region.root == developer)
        );
        let resolved = ResolvedRegions::resolve(&boundary.regions());
        let selection = resolved.select(&home.join("secret")).unwrap();
        assert_eq!(selection.access(), None, "bundle {swap_bundle}");
    }
}

// Given: a Cargo cache inside a writable allowed HOME subtree, classified writable when the plan
// was made, or missing then / When: its source becomes a link to a directory outside before the
// snapshot validates the plan / Then: the snapshot keeps the classified root or its absence and
// grants nothing outside.
#[test]
fn a_cache_source_redirected_after_classification_grants_nothing_outside() {
    for present in [true, false] {
        let layout = Layout::new();
        let home = layout.dir("home");
        let shared = layout.dir("home/shared");
        let outside = layout.dir("outside");
        let cargo = shared.join("cargo");
        let source = cargo.join("registry/src");
        if present {
            fs::create_dir_all(&source).unwrap();
        } else {
            fs::create_dir_all(source.parent().unwrap()).unwrap();
        }
        let boundary = SandboxBoundary {
            host_home: Some(home.clone()),
            ..layout
                .boundary()
                .cargo_cache(&cargo)
                .with_allowed(LivePaths::new(vec![shared.clone()]), PathAccess::ReadWrite)
        };
        let plan = boundary.mount_plan(boundary.scratch(), false);
        let classified = plan
            .mounts
            .iter()
            .find(|mount| mount.cache && mount.host == source)
            .expect("the cache source is planned at its own path");
        assert_eq!(classified.access, PathAccess::ReadWrite);

        if present {
            if !redirect(&source, &outside, &layout) {
                return;
            }
        } else if !link(&outside, &source) {
            return;
        }

        let snapshot = BoundarySnapshot::from_plan(plan);
        assert_eq!(
            snapshot.access(&outside.join("x")),
            None,
            "present {present}"
        );
        assert_eq!(
            snapshot.access(&shared.join("x")),
            Some(PathAccess::ReadWrite)
        );
    }
}

#[test]
fn scratch_only_and_normal_writes_use_the_same_snapshot_for_file_tools() {
    use PathAccess::{ReadOnly, ReadWrite};
    let layout = Layout::new();
    let project = layout.root.join("project");
    let declared = layout.dir("declared");
    let extra = layout.dir("extra");
    let scratch = layout.dir("scratch");
    let boundary = layout
        .boundary()
        .with_allowed(LivePaths::new(vec![declared.clone()]), ReadWrite)
        .read_write(&extra)
        .with_scratch(&scratch);
    for (boundary, access, extra_access) in [
        (boundary.clone(), ReadWrite, Some(ReadWrite)),
        (boundary.scratch_only_writes(), ReadOnly, None),
    ] {
        let snapshot = boundary.snapshot();
        snapshot.require_complete().unwrap();
        let files = ResolvedRegions::from_snapshot(&snapshot);
        for (root, expected) in [
            (&project, Some(access)),
            (&declared, Some(access)),
            (&extra, extra_access),
            (&scratch, Some(ReadWrite)),
        ] {
            let location = root.join("child");
            assert_eq!(snapshot.access(&location), expected);
            assert_eq!(files.select(&location).unwrap().access(), expected);
        }
    }
}
