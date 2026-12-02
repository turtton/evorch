//! A path that follows a link inside the allowed area and afterwards one
//! outside it is refused while planning, whatever the final file is.

#![cfg(unix)]

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use apply_patch::{ApplyPatchError, ErrorClass, FileContents, PatchFs, Probe, StdFs, plan_with};

/// [`StdFs`] that treats the given directories as the allowed area, and
/// records what it was asked to read.
#[derive(Debug)]
struct Confined {
    areas: Vec<PathBuf>,
    inner: StdFs,
    reads: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
}

impl PatchFs for Confined {
    fn probe(&mut self, entry: &Path) -> io::Result<Probe> {
        self.inner.probe(entry)
    }

    fn read_file(&mut self, entry: &Path) -> io::Result<FileContents> {
        self.reads.lock().unwrap().push(entry.to_path_buf());
        self.inner.read_file(entry)
    }

    fn within_allowed_area(&mut self, location: &Path) -> bool {
        self.areas.iter().any(|area| location.starts_with(area))
    }

    fn create_parent_dirs(&mut self, entry: &Path) -> io::Result<()> {
        self.inner.create_parent_dirs(entry)
    }

    fn write_file(
        &mut self,
        entry: &Path,
        content: &str,
        mode: Option<Permissions>,
    ) -> io::Result<()> {
        self.inner.write_file(entry, content, mode)
    }

    fn remove_file(&mut self, entry: &Path) -> io::Result<()> {
        self.inner.remove_file(entry)
    }
}

struct Layout {
    _dir: tempfile::TempDir,
    root: PathBuf,
    reads: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
}

impl Layout {
    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn fs(&self) -> Box<Confined> {
        Box::new(Confined {
            areas: vec![self.path("ws"), self.path("other")],
            inner: StdFs,
            reads: self.reads.clone(),
        })
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path(relative)).unwrap()
    }
}

/// `ws` and `other` are the allowed area; `out` is not.
///
/// ```text
/// ws/real, ws/real2      files
/// ws/enter -> out/hop            (inside link, then an outside link)
/// out/hop  -> ws/real            (outside link back in)
/// out/entry -> ws/real           (outside link that is the first link)
/// ws/direct -> other/target      (inside link to another allowed directory)
/// other/target -> real2 file     (link inside the other directory)
/// ws/dir -> out/dl, out/dl -> ws/sub   (directory links: inside, then outside)
/// alias -> ws                    (outside link above the area)
/// ```
fn layout() -> Layout {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for sub in ["ws", "other", "out", "ws/sub"] {
        fs::create_dir_all(root.join(sub)).unwrap();
    }
    fs::write(root.join("ws/real"), "old\n").unwrap();
    fs::write(root.join("ws/real2"), "old\n").unwrap();
    fs::write(root.join("ws/sub/f"), "old\n").unwrap();
    symlink(root.join("out/hop"), root.join("ws/enter")).unwrap();
    symlink(root.join("ws/real"), root.join("out/hop")).unwrap();
    symlink(root.join("ws/real"), root.join("out/entry")).unwrap();
    symlink(root.join("other/target"), root.join("ws/direct")).unwrap();
    symlink(root.join("ws/real2"), root.join("other/target")).unwrap();
    symlink(root.join("out/dl"), root.join("ws/dir")).unwrap();
    symlink(root.join("ws/sub"), root.join("out/dl")).unwrap();
    symlink(root.join("ws"), root.join("alias")).unwrap();
    Layout {
        _dir: dir,
        root,
        reads: Default::default(),
    }
}

fn update(path: &Path) -> String {
    format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch",
        path.display()
    )
}

fn assert_chain_refusal(error: ApplyPatchError, layout: &Layout, link: &str) {
    let ApplyPatchError::LinkChain { link: found, .. } = &error else {
        panic!("expected a link chain refusal, got {error:?}");
    };
    assert_eq!(found, &layout.path(link));
    assert_eq!(error.class(), ErrorClass::Path);
    assert!(
        error
            .to_string()
            .contains("Specify the path again with every symbolic link already resolved"),
        "{error}"
    );
}

#[test]
fn a_final_link_chain_that_leaves_and_returns_is_refused_before_anything_is_read() {
    let layout = layout();

    let error = plan_with(&update(&layout.path("ws/enter")), None, layout.fs()).unwrap_err();

    assert_chain_refusal(error, &layout, "out/hop");
    assert!(layout.reads.lock().unwrap().is_empty());
    assert_eq!(layout.read("ws/real"), "old\n");
}

#[test]
fn a_directory_link_chain_that_leaves_and_returns_is_refused() {
    let layout = layout();

    let error = plan_with(&update(&layout.path("ws/dir/f")), None, layout.fs()).unwrap_err();

    assert_chain_refusal(error, &layout, "out/dl");
    assert!(layout.reads.lock().unwrap().is_empty());
}

#[test]
fn deleting_through_such_a_chain_is_refused_too() {
    let layout = layout();
    let patch = format!(
        "*** Begin Patch\n*** Delete File: {}\n*** End Patch",
        layout.path("ws/enter").display()
    );

    let error = plan_with(&patch, None, layout.fs()).unwrap_err();

    assert_chain_refusal(error, &layout, "out/hop");
    assert!(layout.path("ws/enter").symlink_metadata().is_ok());
}

#[test]
fn a_link_that_starts_outside_the_area_is_followed_in() {
    let layout = layout();

    let plan = plan_with(&update(&layout.path("out/entry")), None, layout.fs()).unwrap();
    plan.commit().unwrap();

    assert_eq!(layout.read("ws/real"), "new\n");
    assert!(
        layout
            .path("out/entry")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
}

#[test]
fn links_above_the_area_and_between_allowed_directories_are_followed() {
    let layout = layout();

    plan_with(&update(&layout.path("alias/real")), None, layout.fs())
        .unwrap()
        .commit()
        .unwrap();
    plan_with(&update(&layout.path("ws/direct")), None, layout.fs())
        .unwrap()
        .commit()
        .unwrap();

    assert_eq!(layout.read("ws/real"), "new\n");
    assert_eq!(layout.read("ws/real2"), "new\n");
}

#[test]
fn a_refused_hunk_changes_nothing_of_the_other_hunks() {
    let layout = layout();
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-old\n+new\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch",
        layout.path("ws/real2").display(),
        layout.path("ws/enter").display()
    );

    let error = plan_with(&patch, None, layout.fs()).unwrap_err();

    assert_chain_refusal(error, &layout, "out/hop");
    assert_eq!(layout.read("ws/real2"), "old\n");
    assert_eq!(layout.read("ws/real"), "old\n");
}

#[test]
fn the_link_history_is_kept_per_path_not_across_hunks() {
    let layout = layout();
    // The first hunk follows a link inside the area; the second path starts
    // with a link outside it, which is allowed on its own.
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-old\n+new\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch",
        layout.path("ws/direct").display(),
        layout.path("out/entry").display()
    );

    plan_with(&patch, None, layout.fs())
        .unwrap()
        .commit()
        .unwrap();

    assert_eq!(layout.read("ws/real"), "new\n");
    assert_eq!(layout.read("ws/real2"), "new\n");
}

#[test]
fn both_ends_of_a_move_are_judged() {
    for (source, destination, link) in [
        ("ws/enter", "ws/moved", "out/hop"),
        ("ws/real2", "ws/enter", "out/hop"),
    ] {
        let layout = layout();
        let patch = format!(
            "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-old\n+new\n*** End Patch",
            layout.path(source).display(),
            layout.path(destination).display()
        );

        let error = plan_with(&patch, None, layout.fs()).unwrap_err();

        assert_chain_refusal(error, &layout, link);
        assert_eq!(layout.read("ws/real2"), "old\n");
        assert_eq!(layout.read("ws/real"), "old\n");
        assert!(!layout.path("ws/moved").exists());
    }
}
