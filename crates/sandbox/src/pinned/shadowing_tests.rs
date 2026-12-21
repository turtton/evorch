use super::*;
#[cfg(any(target_os = "macos", windows))]
use crate::boundary::{LivePaths, SandboxBoundary, ThreadReadDirectory};

pub(super) fn region(path: &Path, access: PathAccess) -> BoundaryRegion {
    BoundaryRegion {
        path: path.to_owned(),
        access,
        identity: None,
        fixed_root: false,
    }
}

// Given: regions resolved while a read-only directory (ordinary, then pinned) inside a writable one
// still had its first name / When: only the case of that name changes and a target below it is
// selected by its new real path / Then: neither the writable parent nor the read-only region
// grants anything there and opening is refused; a fresh snapshot follows the new spelling.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn a_case_only_rename_after_resolution_gives_no_access_until_the_next_snapshot() {
    for pinned in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap().join("Allowed");
        let locked = parent.join("Locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("f"), b"x").unwrap();
        let boundary = SandboxBoundary::new(temp.path().join("project"))
            .without_tool_caches()
            .with_allowed(LivePaths::new(vec![parent.clone()]), PathAccess::ReadWrite);
        let boundary = if pinned {
            boundary.with_thread_read_directory(ThreadReadDirectory::capture(&locked).unwrap())
        } else {
            boundary.read_only(&locked)
        };
        let regions = ResolvedRegions::from_snapshot(&boundary.snapshot());

        let renamed = parent.join("LOCKED");
        #[cfg(target_os = "macos")]
        std::fs::rename(&locked, &renamed).unwrap();
        #[cfg(windows)]
        {
            // A case-insensitive rename can be a no-op. Use an intermediate
            // spelling so the real directory name must actually change.
            let aside = parent.join("aside");
            std::fs::rename(&locked, &aside).unwrap();
            std::fs::rename(&aside, &renamed).unwrap();
        }
        let file = renamed.join("f").canonicalize().unwrap();
        assert!(file.starts_with(&renamed), "{file:?}");
        for selection in [
            regions.select(&file).unwrap(),
            regions.select_entry(&file).unwrap(),
            regions.select(&renamed).unwrap(),
            regions.select_entry(&renamed).unwrap(),
        ] {
            assert_eq!(selection.access(), None, "pinned: {pinned}");
        }
        let error = regions.select(&file).unwrap().open().unwrap_err();
        assert!(is_path_changed(&error), "pinned: {pinned}: {error}");

        let fresh = ResolvedRegions::from_snapshot(&boundary.snapshot());
        let selection = fresh.select(&file).unwrap();
        assert_eq!(
            selection.access(),
            Some(PathAccess::ReadOnly),
            "pinned: {pinned}"
        );
        assert_eq!(
            std::io::read_to_string(selection.open().unwrap().into_file()).unwrap(),
            "x"
        );
    }
}

// Given: regions resolved with a writable directory W / When: W is moved to the ungranted X and a
// new W is made in its place / Then: X and everything below it get no access by being W's old
// directory, and opening through X is refused, while the new W keeps W's access by name.
#[test]
fn a_moved_region_directory_lends_no_access_to_its_new_name() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let writable = base.join("w");
    let moved = base.join("x");
    std::fs::create_dir(&writable).unwrap();
    std::fs::write(writable.join("f"), b"x").unwrap();
    let regions = ResolvedRegions::resolve(&[region(&writable, PathAccess::ReadWrite)]);

    std::fs::rename(&writable, &moved).unwrap();
    std::fs::create_dir(&writable).unwrap();
    for selection in [
        regions.select(&moved.join("f")).unwrap(),
        regions.select_entry(&moved.join("f")).unwrap(),
        regions.select(&moved).unwrap(),
        regions.select_entry(&moved).unwrap(),
    ] {
        assert_eq!(selection.access(), None, "{:?}", selection.location());
    }
    let error = regions
        .select(&moved.join("f"))
        .unwrap()
        .open()
        .unwrap_err();
    assert!(is_path_changed(&error), "{error}");
    let error = regions
        .select_entry(&moved.join("f"))
        .unwrap()
        .open_entry()
        .unwrap_err();
    assert!(is_path_changed(&error), "{error}");
    assert_eq!(
        regions.select(&writable.join("f")).unwrap().access(),
        Some(PathAccess::ReadWrite)
    );
}

// Given: a writable region and a read-only region with precedence / When: after the selection, the
// read-only directory is moved in under the name of the walk's region root, or of the target
// opened for reading or as a pass-through directory / Then: each open is refused.
#[test]
fn a_region_with_precedence_moved_onto_the_root_or_the_target_is_refused() {
    for case in ["root", "target", "pass-through"] {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let writable = base.join("w");
        let locked = base.join("locked");
        for dir in [&writable, &locked, &writable.join("d")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("f"), b"x").unwrap();
        }
        let regions = ResolvedRegions::resolve(&[
            region(&writable, PathAccess::ReadWrite),
            region(&locked, PathAccess::ReadOnly),
        ]);
        let (target, swapped) = match case {
            "root" => (writable.join("f"), writable.clone()),
            _ => (writable.join("d"), writable.join("d")),
        };
        let selection = regions.select(&target).unwrap();
        assert_eq!(selection.access(), Some(PathAccess::ReadWrite), "{case}");
        let mut swap = |path: &Path| {
            if path == swapped {
                std::fs::rename(&swapped, base.join("aside")).unwrap();
                std::fs::rename(&locked, &swapped).unwrap();
            }
        };
        let error = if case == "pass-through" {
            selection.open_pass_through_observed(&mut swap).unwrap_err()
        } else {
            selection.open_observed(&mut swap).unwrap_err()
        };
        assert!(is_path_changed(&error), "{case}: {error}");
    }
}

// Given: a target selected below a writable region, with a read-only region inside it / When: the
// read-only directory is moved in under the name the walk is about to open / Then: the open is
// refused instead of writing inside the read-only directory through the writable selection.
#[test]
fn a_walk_into_a_region_with_precedence_under_another_name_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap().join("allowed");
    let locked = parent.join("locked");
    let other = parent.join("other");
    for dir in [&locked, &other] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("f"), b"x").unwrap();
    }
    let regions = ResolvedRegions::resolve(&[
        region(&parent, PathAccess::ReadWrite),
        region(&locked, PathAccess::ReadOnly),
    ]);
    let selection = regions.select(&other.join("f")).unwrap();
    assert_eq!(selection.access(), Some(PathAccess::ReadWrite));
    let error = selection
        .open_entry_observed(&mut |path| {
            if path == other {
                std::fs::rename(&other, parent.join("moved")).unwrap();
                std::fs::rename(&locked, &other).unwrap();
            }
        })
        .unwrap_err();
    assert!(is_path_changed(&error), "{error}");
}

// Given a writable path with two missing parents, when its ancestor
// is replaced by a higher-priority read-only directory between selection
// and open, even the first missing component must stay absent.
#[test]
fn a_shadowed_ancestor_cannot_receive_new_directories() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let parent = base.join("parent");
    let locked = base.join("locked");
    let other = parent.join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::create_dir(&locked).unwrap();
    let regions = ResolvedRegions::resolve(&[
        region(&parent, PathAccess::ReadWrite),
        region(&locked, PathAccess::ReadOnly),
    ]);
    let selection = regions.select_entry(&other.join("a/b/file")).unwrap();
    assert_eq!(selection.access(), Some(PathAccess::ReadWrite));
    std::fs::rename(&other, base.join("aside")).unwrap();
    std::fs::rename(&locked, &other).unwrap();
    let err = selection
        .open_entry_creating_parents_observed(&mut |_| {})
        .unwrap_err();
    assert!(is_path_changed(&err), "{err}");
    assert!(!other.join("a").exists());
}

#[cfg(windows)]
#[test]
fn recapturing_a_private_directory_checks_its_parents_and_identity() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let parent = base.join("parent");
    std::fs::create_dir(&parent).unwrap();
    let locked = parent.join("locked");
    windows_security::create_private(&locked).unwrap();
    let pinned = ThreadReadDirectory::capture_private(&locked).unwrap();
    let renamed = base.join("PARENT");
    let aside = base.join("aside");
    std::fs::rename(&parent, &aside).unwrap();
    std::fs::rename(&aside, &renamed).unwrap();
    assert_eq!(pinned.current().unwrap().path(), renamed.join("locked"));
    std::fs::rename(&renamed, base.join("old")).unwrap();
    let status = std::process::Command::new(
        windows_security::system_directory()
            .unwrap()
            .join("cmd.exe"),
    )
    .current_dir(temp.path())
    .args(["/d", "/c", "mklink", "/j", "parent", "old"])
    .status()
    .unwrap();
    assert!(status.success());
    assert!(locked.is_dir());
    assert!(!pinned.is_current());
    std::fs::remove_dir(&parent).unwrap();
    std::fs::create_dir(&parent).unwrap();
    windows_security::create_private(&locked).unwrap();
    assert!(!pinned.is_current());
}

// Given a writable root and a directory with precedence above a matching
// subtree, when that directory is moved onto the root's parent after selection,
// even a matching relative path must be refused before opening the root.
#[test]
fn a_moved_read_only_region_above_the_selected_root_stops_the_walk() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let parent = base.join("parent");
    let locked = base.join("locked");
    let writable = parent.join("w");
    for root in [&writable, &locked.join("w")] {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("f"), b"x").unwrap();
    }
    let regions = ResolvedRegions::resolve(&[
        region(&writable, PathAccess::ReadWrite),
        region(&locked, PathAccess::ReadOnly),
    ]);
    let path = writable.join("f");
    let selection = regions.select(&path).unwrap();
    assert_eq!(selection.access(), Some(PathAccess::ReadWrite));
    let error = selection
        .open_observed(&mut |component| {
            assert_ne!(component, writable);
            if component == parent {
                std::fs::rename(&parent, base.join("aside")).unwrap();
                std::fs::rename(&locked, &parent).unwrap();
            }
        })
        .unwrap_err();
    assert!(is_path_changed(&error), "{error}");
    assert_eq!(regions.select(&path).unwrap().access(), None);
}
