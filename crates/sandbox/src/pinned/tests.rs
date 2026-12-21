use std::io::Read as _;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;
use crate::boundary::{LivePaths, SandboxBoundary, ThreadReadDirectory};

const SECRET: &str = "outside-secret";

struct Layout {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    outside: PathBuf,
}

/// `workspace/dir/file.txt` holds "inside", `outside/dir/file.txt` holds the secret.
fn layout() -> Layout {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let workspace = base.join("workspace");
    let outside = base.join("outside");
    for (root, text) in [(&workspace, "inside"), (&outside, SECRET)] {
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/file.txt"), text).unwrap();
    }
    Layout {
        _temp: temp,
        workspace,
        outside,
    }
}

fn region(path: &Path, access: PathAccess) -> BoundaryRegion {
    BoundaryRegion {
        path: path.to_owned(),
        access: Some(access),
        identity: None,
        fixed_root: false,
    }
}

fn select(regions: &[BoundaryRegion], location: &Path) -> TargetSelection {
    TargetSelection::select(regions, location).expect("absolute location")
}

fn read_text(opened: OpenedTarget) -> String {
    assert_eq!(opened.kind(), TargetKind::File);
    let mut text = String::new();
    opened.into_file().read_to_string(&mut text).unwrap();
    text
}

/// Replaces `path` with a link to `target` the moment the walk reaches it.
fn swap_for_link<'a>(path: &'a Path, target: &'a Path) -> impl FnMut(&Path) + 'a {
    let mut done = false;
    move |reached| {
        if !done && reached == path {
            done = true;
            let moved = path.with_extension("moved");
            std::fs::rename(path, moved).unwrap();
            symlink(target, path).unwrap();
        }
    }
}

fn assert_refused(result: io::Result<OpenedTarget>) {
    let error = result.expect_err("the swapped path must not be opened");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
}

// Given: a file selected inside the workspace
// When: a middle directory is replaced by a link to outside before the walk reaches it
// Then: the open is refused and the outside file is not read
#[test]
fn a_middle_component_swapped_for_a_link_is_refused() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let selection = select(&regions, &layout.workspace.join("dir/file.txt"));
    let dir = layout.workspace.join("dir");
    let outside = layout.outside.join("dir");

    assert_refused(selection.open_observed(&mut swap_for_link(&dir, &outside)));
}

#[test]
fn a_final_name_swapped_for_a_link_is_refused() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let file = layout.workspace.join("dir/file.txt");
    let selection = select(&regions, &file);

    assert_refused(selection.open_observed(&mut swap_for_link(
        &file,
        &layout.outside.join("dir/file.txt"),
    )));
}

#[test]
fn a_region_root_swapped_for_a_link_is_refused() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let selection = select(&regions, &layout.workspace.join("dir/file.txt"));

    assert_refused(selection.open_observed(&mut swap_for_link(&layout.workspace, &layout.outside)));
}

// Given: a directory selected as the target itself
// When: it is swapped for a link before the final open
// Then: the listing is refused as well
#[test]
fn a_selected_directory_swapped_for_a_link_is_refused() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let dir = layout.workspace.join("dir");
    let selection = select(&regions, &dir);

    assert_refused(selection.open_observed(&mut swap_for_link(&dir, &layout.outside.join("dir"))));
}

// Given: a file opened through its selection
// When: its name is replaced by a link to outside afterwards
// Then: the descriptor still reads the file that was checked
#[test]
fn an_opened_file_is_unaffected_by_later_renames() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let file = layout.workspace.join("dir/file.txt");
    let opened = select(&regions, &file).open().unwrap();

    std::fs::remove_file(&file).unwrap();
    symlink(layout.outside.join("dir/file.txt"), &file).unwrap();

    assert_eq!(read_text(opened), "inside");
}

#[test]
fn a_link_that_is_selected_directly_is_not_followed() {
    let layout = layout();
    let link = layout.workspace.join("link");
    symlink(layout.outside.join("dir/file.txt"), &link).unwrap();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];

    assert_refused(select(&regions, &link).open());
}

#[test]
fn a_fifo_is_reported_without_blocking() {
    let layout = layout();
    let fifo = layout.workspace.join("pipe");
    // `rustix::fs::mknodat` does not exist on Apple targets, `mkfifo(3)` does on every Unix.
    let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];

    let opened = select(&regions, &fifo).open().unwrap();

    assert_eq!(opened.kind(), TargetKind::Other);
}

#[test]
fn a_directory_is_opened_for_listing() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];

    let opened = select(&regions, &layout.workspace.join("dir"))
        .open()
        .unwrap();
    assert_eq!(opened.kind(), TargetKind::Directory);
    let fd = opened.into_fd();
    let names: Vec<_> = rustix::fs::Dir::read_from(&fd)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_bytes().to_vec())
        .filter(|name| name != b"." && name != b"..")
        .collect();

    assert_eq!(names, [b"file.txt".to_vec()]);
}

#[test]
fn a_missing_name_is_not_found() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];

    let error = select(&regions, &layout.workspace.join("dir/absent"))
        .open()
        .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

// Given: a directory the user may search but not read (mode 0100)
// When: a known file below it is opened
// Then: it is read, because a pass-through ancestor needs no read permission
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_search_only_ancestor_lets_a_known_name_through() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let dir = layout.workspace.join("dir");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o100)).unwrap();
    let selection = select(&regions, &dir.join("file.txt"));

    let text = selection.open().map(read_text);

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(text.unwrap(), "inside");
}

#[test]
fn the_last_region_covering_a_location_decides_and_others_cover_nothing() {
    let layout = layout();
    let file = layout.workspace.join("dir/file.txt");
    let regions = [
        region(&layout.workspace, PathAccess::ReadWrite),
        region(&layout.outside, PathAccess::ReadOnly),
        region(&layout.workspace.join("dir"), PathAccess::ReadOnly),
        region(&layout.workspace.join("absent"), PathAccess::ReadWrite),
    ];

    assert_eq!(select(&regions, &file).access(), Some(PathAccess::ReadOnly));
    assert_eq!(
        select(&regions, &layout.workspace.join("other")).access(),
        Some(PathAccess::ReadWrite)
    );
    let unlisted = select(&regions[1..2], &file);
    assert_eq!(unlisted.access(), None);
    assert_eq!(unlisted.location(), file);
    assert_eq!(read_text(unlisted.open().unwrap()), "inside");
    assert!(TargetSelection::select(&regions, Path::new("relative")).is_none());
}

#[test]
fn a_single_file_region_opens_as_its_own_root() {
    let layout = layout();
    let file = layout.workspace.join("dir/file.txt");
    let regions = [region(&file, PathAccess::ReadOnly)];

    assert_eq!(read_text(select(&regions, &file).open().unwrap()), "inside");
}

// Given: a thread directory pinned at run start, as the boundary lists it
// When: it is replaced by another directory under the same name
// Then: the selected root no longer matches and nothing below it is opened
#[test]
fn a_thread_directory_must_still_be_the_pinned_one() {
    for private in [false, true] {
        let layout = layout();
        let pinned = layout.workspace.join("thread");
        std::fs::create_dir(&pinned).unwrap();
        std::fs::set_permissions(&pinned, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(pinned.join("note.txt"), "pinned").unwrap();
        let identity = if private {
            ThreadReadDirectory::capture_private(&pinned).unwrap()
        } else {
            ThreadReadDirectory::capture(&pinned).unwrap()
        };
        let boundary = SandboxBoundary::new(layout.outside.clone())
            .with_thread_read_directory(identity)
            .without_tool_caches();
        let regions = boundary.regions();
        let selection = select(&regions, &pinned.join("note.txt"));
        assert_eq!(read_text(selection.open().unwrap()), "pinned");

        std::fs::rename(&pinned, layout.workspace.join("old")).unwrap();
        std::fs::create_dir(&pinned).unwrap();
        std::fs::set_permissions(&pinned, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(pinned.join("note.txt"), "replacement").unwrap();

        assert_refused(selection.open());
    }
}

#[test]
fn a_private_thread_directory_must_keep_its_mode() {
    let layout = layout();
    let pinned = layout.workspace.join("thread");
    std::fs::create_dir(&pinned).unwrap();
    std::fs::set_permissions(&pinned, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(pinned.join("note.txt"), "pinned").unwrap();
    let boundary = SandboxBoundary::new(layout.outside.clone())
        .with_thread_read_directory(ThreadReadDirectory::capture_private(&pinned).unwrap())
        .without_tool_caches();
    let regions = boundary.regions();
    let selection = select(&regions, &pinned.join("note.txt"));

    std::fs::set_permissions(&pinned, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_refused(selection.open());
}

#[test]
fn allowed_directories_are_selected_from_one_listing() {
    let layout = layout();
    let live = LivePaths::new(vec![layout.outside.clone()]);
    let boundary = SandboxBoundary::new(layout.workspace.clone())
        .with_allowed(live.clone(), PathAccess::ReadOnly)
        .without_tool_caches();
    let regions = boundary.regions();
    let file = layout.outside.join("dir/file.txt");
    let selection = select(&regions, &file);

    live.set(Vec::new());

    assert_eq!(selection.access(), Some(PathAccess::ReadOnly));
    assert_eq!(read_text(selection.open().unwrap()), SECRET);
}

// Given: the entry a change is made to
// When: an ancestor is replaced by a link before the parent is opened
// Then: no parent is returned
#[test]
fn an_entry_parent_is_opened_without_following_links() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let file = layout.workspace.join("dir/new.txt");
    let selection = select(&regions, &file);
    let dir = layout.workspace.join("dir");

    let error = selection
        .open_entry_observed(&mut swap_for_link(&dir, &layout.outside.join("dir")))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(!layout.outside.join("dir/new.txt").exists());

    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(dir.with_extension("moved"), &dir).unwrap();
    let entry = selection.open_entry().unwrap();
    assert_eq!(entry.name(), "new.txt");
    std::fs::rename(&dir, dir.with_extension("again")).unwrap();
    symlink(layout.outside.join("dir"), &dir).unwrap();
    let permissions = std::fs::Permissions::from_mode(0o600);
    create_child_file(entry.parent(), entry.name(), &permissions).unwrap();
    assert!(!layout.outside.join("dir/new.txt").exists());
    assert!(dir.with_extension("again").join("new.txt").exists());
}
#[test]
fn creation_below_a_parent_refuses_existing_names_and_links() {
    let layout = layout();
    let parent = rustix::fs::open(&layout.workspace, DIRECTORY, Mode::empty()).unwrap();
    let permissions = std::fs::Permissions::from_mode(0o640);
    symlink(&layout.outside, layout.workspace.join("linked")).unwrap();
    symlink(
        layout.outside.join("dir/file.txt"),
        layout.workspace.join("file"),
    )
    .unwrap();

    assert!(open_or_create_child_directory(&parent, OsStr::new("linked")).is_err());
    assert!(create_child_file(&parent, OsStr::new("file"), &permissions).is_err());
    assert!(create_child_file(&parent, OsStr::new("dir"), &permissions).is_err());
    assert_eq!(
        std::fs::read_to_string(layout.outside.join("dir/file.txt")).unwrap(),
        SECRET
    );

    let made = open_or_create_child_directory(&parent, OsStr::new("made")).unwrap();
    assert!(open_or_create_child_directory(&parent, OsStr::new("made")).is_ok());
    let created = create_child_file(&made, OsStr::new("log"), &permissions).unwrap();
    assert_eq!(
        created.metadata().unwrap().permissions().mode() & 0o777,
        0o640
    );
    remove_child_file(&made, OsStr::new("log")).unwrap();
    assert!(!layout.workspace.join("made/log").exists());
}

// Given: a root the caller recorded as canonical and selects below it
// When: the root is replaced by a link to another directory before the selection
// Then: the recorded root is not resolved again, so nothing below the link is
// selected, and a selection made before the replacement still refuses the link
#[test]
fn a_recorded_root_is_not_resolved_again_when_a_link_replaces_it() {
    let layout = layout();
    let recorded = layout.workspace.clone();
    let file = recorded.join("dir/file.txt");
    let selected_before = TargetSelection::select_within(&recorded, PathAccess::ReadWrite, &file)
        .expect("below the recorded root");
    std::fs::rename(&recorded, recorded.with_extension("moved")).unwrap();
    symlink(&layout.outside, &recorded).unwrap();

    assert!(
        TargetSelection::select_within(
            &recorded,
            PathAccess::ReadWrite,
            &layout.outside.join("dir/file.txt")
        )
        .is_none()
    );
    let selected_after = TargetSelection::select_within(&recorded, PathAccess::ReadWrite, &file)
        .expect("below the recorded root as written");

    for selection in [selected_before, selected_after] {
        assert_eq!(selection.location(), file);
        assert_refused(selection.open());
    }
    let resolving = [region(&recorded, PathAccess::ReadWrite)];
    assert_eq!(
        select(&resolving, &layout.outside.join("dir/file.txt")).location(),
        layout.outside.join("dir/file.txt"),
        "the resolving selection is the one that would follow the link"
    );
}

#[test]
fn select_within_refuses_locations_that_are_not_below_the_root() {
    let layout = layout();
    let root = layout.workspace.clone();

    for location in [
        layout.outside.join("dir/file.txt"),
        PathBuf::from("relative"),
        root.parent().unwrap().to_owned(),
    ] {
        assert!(
            TargetSelection::select_within(&root, PathAccess::ReadWrite, &location).is_none(),
            "{}",
            location.display()
        );
    }
    assert!(
        TargetSelection::select_within(Path::new("relative"), PathAccess::ReadWrite, &root)
            .is_none()
    );
}

// Given: an output directory with write and search permission but none to read
// When: it is opened as a pass-through parent and a file is created in it
// Then: that works, although listing it (and so a read-mode open) is not allowed
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_pass_through_directory_needs_no_read_permission() {
    let layout = layout();
    let directory = layout.workspace.join("dir");
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o300)).unwrap();
    let selection =
        TargetSelection::select_within(&layout.workspace, PathAccess::ReadWrite, &directory)
            .unwrap();
    let workspace =
        TargetSelection::select_within(&layout.workspace, PathAccess::ReadWrite, &layout.workspace)
            .unwrap()
            .open_pass_through()
            .unwrap();

    let by_selection = selection.open_pass_through();
    let by_name = open_or_create_child_directory(&workspace, OsStr::new("dir"));
    let created = by_name.as_ref().ok().map(|parent| {
        create_child_file(
            parent,
            OsStr::new("made.log"),
            &std::fs::Permissions::from_mode(0o600),
        )
    });
    let listed = open_child_directory(&workspace, OsStr::new("dir"));

    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(by_selection.is_ok(), "{by_selection:?}");
    assert!(created.is_some_and(|created| created.is_ok()));
    assert!(layout.workspace.join("dir/made.log").exists());
    assert!(listed.is_err(), "a read-mode open needs read permission");
}

#[test]
fn the_directories_passed_inside_the_region_come_with_the_target() {
    // Given: a region and a file two levels below its root.
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let file = layout.workspace.join("dir/file.txt");
    let selection = select(&regions, &file);

    // When: it is opened with its ancestors.
    let (opened, ancestors) = selection.open_with_ancestors().unwrap();

    // Then: the file is read, and the region root and `dir` are returned in order,
    // each as the very directory that holds the next name.
    assert_eq!(read_text(opened), "inside");
    let paths: Vec<&Path> = ancestors.iter().map(Ancestor::path).collect();
    assert_eq!(
        paths,
        [layout.workspace.as_path(), &layout.workspace.join("dir")]
    );
    let inner = open_child_file(ancestors[1].fd(), OsStr::new("file.txt")).unwrap();
    assert_eq!(read_text_of(inner), "inside");
}

#[test]
fn a_target_that_is_the_region_root_has_no_ancestors() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];

    let (opened, ancestors) = select(&regions, &layout.workspace)
        .open_with_ancestors()
        .unwrap();

    assert_eq!(opened.kind(), TargetKind::Directory);
    assert!(ancestors.is_empty());
}

#[test]
fn an_ancestor_swapped_for_a_link_fails_the_open_with_ancestors() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let dir = layout.workspace.join("dir");
    let selection = select(&regions, &dir.join("file.txt"));

    let result = selection
        .open_with_ancestors_observed(&mut swap_for_link(&dir, &layout.outside.join("dir")));

    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
}

fn read_text_of(mut file: File) -> String {
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    text
}

// Given: an entry below directories that do not exist yet
// When: its parent is opened with creation
// Then: the directories are made one by one below the region root, and the entry is not
#[test]
fn missing_parents_are_created_below_the_region_root() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let selection = select(&regions, &layout.workspace.join("a/b/new.txt"));

    let entry = selection
        .open_entry_creating_parents_observed(&mut |_| {})
        .unwrap();

    assert_eq!(entry.name(), "new.txt");
    assert!(layout.workspace.join("a/b").is_dir());
    assert!(!layout.workspace.join("a/b/new.txt").exists());
    let permissions = std::fs::Permissions::from_mode(0o600);
    create_child_file(entry.parent(), entry.name(), &permissions).unwrap();
    assert!(layout.workspace.join("a/b/new.txt").exists());
}

// Given: a parent that has to be created
// When: a link is put in its place before the walk opens it, or the name is a link already
// Then: the link is not followed, nothing is made through it, and the refusal is a changed path
#[test]
fn creating_parents_never_goes_through_a_link() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let selection = select(&regions, &layout.workspace.join("a/b/new.txt"));
    let outside_dir = layout.outside.join("dir");
    let appearing = layout.workspace.join("a");
    let mut done = false;

    let error = selection
        .open_entry_creating_parents_observed(&mut |reached| {
            if !done && reached == layout.workspace {
                done = true;
                symlink(&outside_dir, &appearing).unwrap();
            }
        })
        .unwrap_err();

    assert!(is_path_changed(&error), "{error}");
    assert!(!outside_dir.join("b").exists());

    let error = selection
        .open_entry_creating_parents_observed(&mut |_| {})
        .unwrap_err();
    assert!(is_path_changed(&error), "{error}");
    assert!(!outside_dir.join("b").exists());
}

// Given: a selection whose root is a directory that does not exist
// When: parents are to be created
// Then: the root and what is above it are not created
#[test]
fn creation_does_not_make_the_region_root_or_its_ancestors() {
    let layout = layout();
    let missing = layout.workspace.join("absent-root");
    let regions = ResolvedRegions::single(&missing, PathAccess::ReadWrite);
    let selection = regions.select(&missing.join("sub/new.txt")).unwrap();

    let error = selection
        .open_entry_creating_parents_observed(&mut |_| {})
        .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(!missing.exists());
}

// Given: a permission the file system denies, and a path that changed since the check
// When: each fails
// Then: only the second is reported as a changed path
#[test]
fn a_denied_permission_is_not_a_changed_path() {
    let layout = layout();
    let regions = [region(&layout.workspace, PathAccess::ReadWrite)];
    let file = layout.workspace.join("dir/file.txt");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o200)).unwrap();
    let selection = select(&regions, &file);

    let denied = selection.open();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let changed = selection.open_observed(&mut swap_for_link(
        &layout.workspace.join("dir"),
        &layout.outside.join("dir"),
    ));

    if let Err(error) = denied {
        assert!(!is_path_changed(&error), "{error}");
    }
    assert!(is_path_changed(&changed.unwrap_err()));
}

// Given: a directory entry of each kind
// When: it is looked at below its parent
// Then: the kind, the whole mode and the size are reported without following a link or reading
#[test]
fn an_entry_is_described_without_following_or_reading_it() {
    let layout = layout();
    let parent = rustix::fs::open(&layout.workspace, DIRECTORY, Mode::empty()).unwrap();
    symlink(
        layout.outside.join("dir/file.txt"),
        layout.workspace.join("link"),
    )
    .unwrap();
    let file = layout.workspace.join("dir/file.txt");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let dir = open_child_directory(&parent, OsStr::new("dir")).unwrap();

    let stat = stat_child(&dir, OsStr::new("file.txt")).unwrap();
    let link = stat_child(&parent, OsStr::new("link")).unwrap();
    let directory = stat_child(&parent, OsStr::new("dir")).unwrap();
    let absent = stat_child(&parent, OsStr::new("absent")).unwrap_err();

    assert_eq!(stat.kind, ChildKind::File);
    assert_eq!(stat.mode & 0o7777, 0o000);
    assert_eq!(stat.size, "inside".len() as u64);
    assert_eq!(link.kind, ChildKind::Symlink);
    assert_eq!(
        read_child_link(&parent, OsStr::new("link")).unwrap(),
        layout.outside.join("dir/file.txt")
    );
    assert_eq!(directory.kind, ChildKind::Directory);
    assert_eq!(absent.kind(), io::ErrorKind::NotFound);
}

// Given: a directory
// When: a temporary file is made in it and renamed over a link and over a file
// Then: the names are unique and exclusive, the link itself is replaced, and its target is untouched
#[test]
fn a_temporary_file_replaces_the_name_and_never_follows_it() {
    use std::io::Write as _;
    let layout = layout();
    let parent = rustix::fs::open(&layout.workspace, DIRECTORY, Mode::empty()).unwrap();
    symlink(
        layout.outside.join("dir/file.txt"),
        layout.workspace.join("link"),
    )
    .unwrap();

    let (mut first, first_name) = create_temp_file(&parent).unwrap();
    let (_second, second_name) = create_temp_file(&parent).unwrap();
    first.write_all(b"replacement").unwrap();
    rename_child(&parent, &first_name, OsStr::new("link")).unwrap();

    assert_ne!(first_name, second_name);
    assert_eq!(
        std::fs::read_to_string(layout.workspace.join("link")).unwrap(),
        "replacement"
    );
    assert!(
        !std::fs::symlink_metadata(layout.workspace.join("link"))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(layout.outside.join("dir/file.txt")).unwrap(),
        SECRET
    );
    remove_child_file(&parent, &second_name).unwrap();
}

// Given: a location that is exactly a region root, and one below it
// When: they are selected as entries
// Then: the root has a parent to be an entry of and keeps the region's access
#[test]
fn a_region_root_is_selected_as_an_entry_from_above() {
    let layout = layout();
    let regions = ResolvedRegions::resolve(&[region(&layout.workspace, PathAccess::ReadWrite)]);

    let root = regions.select_entry(&layout.workspace).unwrap();
    let below = regions.select_entry(&layout.workspace.join("dir")).unwrap();

    assert_eq!(root.access(), Some(PathAccess::ReadWrite));
    let held = root.open_entry().unwrap();
    assert_eq!(held.name(), "workspace");
    assert_eq!(below.access(), Some(PathAccess::ReadWrite));
    assert_eq!(below.open_entry().unwrap().name(), "dir");
}

// Given: regions resolved while a read-only directory (ordinary, then pinned) inside a writable one
// still had its first name / When: only the case of that name changes and a target below it is
// selected by its new real path / Then: neither the writable parent nor the read-only region
// grants anything there and opening is refused; a fresh snapshot follows the new spelling.
#[cfg(target_os = "macos")]
#[test]
fn a_case_only_rename_after_resolution_gives_no_access_until_the_next_snapshot() {
    for pinned in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap().join("Allowed");
        let locked = parent.join("Locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("f"), b"x").unwrap();
        let boundary = SandboxBoundary::new("/project".into())
            .without_tool_caches()
            .with_allowed(LivePaths::new(vec![parent.clone()]), PathAccess::ReadWrite);
        let boundary = if pinned {
            boundary.with_thread_read_directory(ThreadReadDirectory::capture(&locked).unwrap())
        } else {
            boundary.read_only(&locked)
        };
        let regions = ResolvedRegions::from_snapshot(&boundary.snapshot());

        let renamed = parent.join("LOCKED");
        std::fs::rename(&locked, &renamed).unwrap();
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
        assert_eq!(read_text(selection.open().unwrap()), "x");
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
