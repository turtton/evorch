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
        access,
        identity: None,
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
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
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
