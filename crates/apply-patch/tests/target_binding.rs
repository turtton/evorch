//! A caller that fixed the targets of each path of a patch before planning is
//! asked to confirm every location the planner arrives at, per path and role,
//! before anything is read, planned for writing or created there.

#![cfg(unix)]

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use apply_patch::{
    ApplyPatchError, ErrorClass, FileContents, PatchFs, Probe, StdFs, TargetRole, plan_with,
};

#[derive(Debug, Default)]
struct Log {
    asked: Vec<(PathBuf, TargetRole, PathBuf)>,
    reads: Vec<PathBuf>,
    created: Vec<PathBuf>,
    written: Vec<PathBuf>,
    removed: Vec<PathBuf>,
}

/// [`StdFs`] that says yes only to the locations it was told to expect, and
/// refuses to read, write or remove a location it did not say yes to.
#[derive(Debug)]
struct Fixed {
    expected: Vec<(PathBuf, TargetRole, PathBuf)>,
    confirmed: Vec<PathBuf>,
    log: Arc<Mutex<Log>>,
}

impl Fixed {
    fn confirmed(&self, entry: &Path) -> io::Result<()> {
        if self.confirmed.iter().any(|location| location == entry) {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "{} was accessed without being confirmed",
                entry.display()
            )))
        }
    }
}

impl PatchFs for Fixed {
    fn confirms(&mut self, input: &Path, role: TargetRole, location: &Path) -> bool {
        self.log
            .lock()
            .unwrap()
            .asked
            .push((input.to_path_buf(), role, location.to_path_buf()));
        let yes = self
            .expected
            .iter()
            .any(|(path, kind, at)| path == input && *kind == role && at == location);
        if yes {
            self.confirmed.push(location.to_path_buf());
        }
        yes
    }

    fn probe(&mut self, entry: &Path) -> io::Result<Probe> {
        StdFs.probe(entry)
    }

    fn read_file(&mut self, entry: &Path) -> io::Result<FileContents> {
        self.confirmed(entry)?;
        self.log.lock().unwrap().reads.push(entry.to_path_buf());
        StdFs.read_file(entry)
    }

    fn create_parent_dirs(&mut self, entry: &Path) -> io::Result<()> {
        self.confirmed(entry)?;
        self.log.lock().unwrap().created.push(entry.to_path_buf());
        StdFs.create_parent_dirs(entry)
    }

    fn write_file(
        &mut self,
        entry: &Path,
        content: &str,
        mode: Option<Permissions>,
    ) -> io::Result<()> {
        self.confirmed(entry)?;
        self.log.lock().unwrap().written.push(entry.to_path_buf());
        StdFs.write_file(entry, content, mode)
    }

    fn remove_file(&mut self, entry: &Path) -> io::Result<()> {
        self.confirmed(entry)?;
        self.log.lock().unwrap().removed.push(entry.to_path_buf());
        StdFs.remove_file(entry)
    }
}

struct Layout {
    _dir: tempfile::TempDir,
    root: PathBuf,
    log: Arc<Mutex<Log>>,
}

/// ```text
/// a.txt, d1/f.txt, d2/f.txt      files, all "old"
/// la -> d1/f.txt, lb -> d2/f.txt links to files
/// dl -> d1                       link to a directory
/// ```
fn layout() -> Layout {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for sub in ["d1", "d2"] {
        fs::create_dir(root.join(sub)).unwrap();
    }
    for file in ["a.txt", "d1/f.txt", "d2/f.txt"] {
        fs::write(root.join(file), "old\n").unwrap();
    }
    symlink(root.join("d1/f.txt"), root.join("la")).unwrap();
    symlink(root.join("d2/f.txt"), root.join("lb")).unwrap();
    symlink(root.join("d1"), root.join("dl")).unwrap();
    Layout {
        _dir: dir,
        root,
        log: Default::default(),
    }
}

impl Layout {
    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path(relative)).unwrap()
    }

    /// The caller fixed `input` to the entry `entry` and the file `content`.
    fn fixing(&self, targets: &[(&str, &str, &str)]) -> Box<Fixed> {
        let mut expected = Vec::new();
        for (input, entry, content) in targets {
            expected.push((self.path(input), TargetRole::Entry, self.path(entry)));
            expected.push((self.path(input), TargetRole::Content, self.path(content)));
        }
        Box::new(Fixed {
            expected,
            confirmed: Vec::new(),
            log: self.log.clone(),
        })
    }

    fn untouched(&self) {
        let log = self.log.lock().unwrap();
        assert!(log.created.is_empty(), "{log:?}");
        assert!(log.written.is_empty(), "{log:?}");
        assert!(log.removed.is_empty(), "{log:?}");
        for file in ["a.txt", "d1/f.txt", "d2/f.txt"] {
            assert_eq!(self.read(file), "old\n", "{file}");
        }
    }
}

fn patch(body: &str) -> String {
    format!("*** Begin Patch\n{body}\n*** End Patch")
}

fn update(path: &Path) -> String {
    format!("*** Update File: {}\n@@\n-old\n+new", path.display())
}

fn changed(error: ApplyPatchError) -> (PathBuf, PathBuf) {
    let ApplyPatchError::TargetChanged { path, location } = &error else {
        panic!("expected a target mismatch, got {error:?}");
    };
    assert_eq!(error.class(), ErrorClass::Path);
    let text = error.to_string();
    assert!(
        text.contains("was not approved by this run's file boundary")
            && text.contains("Specify the path again with every symbolic link already resolved"),
        "{text}"
    );
    (path.clone(), location.clone())
}

#[test]
fn a_link_retargeted_to_a_file_fixed_for_another_path_is_not_read_as_this_one() {
    for lb_first in [true, false] {
        let layout = layout();
        let fixed = layout.fixing(&[("la", "la", "d1/f.txt"), ("lb", "lb", "d2/f.txt")]);
        fs::remove_file(layout.path("la")).unwrap();
        symlink(layout.path("d2/f.txt"), layout.path("la")).unwrap();
        let (la, lb) = (update(&layout.path("la")), update(&layout.path("lb")));
        let body = if lb_first {
            format!("{lb}\n{la}")
        } else {
            format!("{la}\n{lb}")
        };

        let error = plan_with(&patch(&body), None, fixed).unwrap_err();

        let (path, location) = changed(error);
        assert_eq!(path, layout.path("la"), "{lb_first}");
        assert_eq!(location, layout.path("d2/f.txt"), "{lb_first}");
        let reads = layout.log.lock().unwrap().reads.clone();
        assert_eq!(
            reads.is_empty(),
            !lb_first,
            "{lb_first}: nothing is read for la"
        );
        assert!(
            reads.iter().all(|read| read == &layout.path("d2/f.txt")),
            "{lb_first}: only the file fixed for lb is read, and as lb: {reads:?}"
        );
        layout.untouched();
    }
}

#[test]
fn a_path_that_does_not_exist_yet_is_refused_while_planning_before_anything_is_created() {
    for body in [
        // an addition below a directory link that now leads elsewhere
        |l: &Layout| {
            format!(
                "{}\n*** Add File: {}\n+new",
                update(&l.path("a.txt")),
                l.path("dl/n/new.txt").display()
            )
        },
        // a move destination below it
        |l: &Layout| {
            format!(
                "{}\n*** Update File: {}\n*** Move to: {}\n@@\n-old\n+moved",
                update(&l.path("a.txt")),
                l.path("d1/f.txt").display(),
                l.path("dl/n/moved.txt").display()
            )
        },
    ] {
        let layout = layout();
        let fixed = layout.fixing(&[
            ("a.txt", "a.txt", "a.txt"),
            ("dl/n/new.txt", "d1/n/new.txt", "d1/n/new.txt"),
            ("dl/n/moved.txt", "d1/n/moved.txt", "d1/n/moved.txt"),
            ("d1/f.txt", "d1/f.txt", "d1/f.txt"),
        ]);
        fs::remove_file(layout.path("dl")).unwrap();
        symlink(layout.path("d2"), layout.path("dl")).unwrap();

        let error = plan_with(&patch(&body(&layout)), None, fixed).unwrap_err();

        let (_, location) = changed(error);
        assert!(location.starts_with(layout.path("d2/n")), "{location:?}");
        layout.untouched();
        assert!(!layout.path("d2/n").exists());
        assert!(!layout.path("d1/n").exists());
    }
}

#[test]
fn the_right_target_of_each_role_is_confirmed_for_deletes_moves_and_repeated_paths() {
    let layout = layout();
    let fixed = layout.fixing(&[
        ("la", "la", "d1/f.txt"),
        ("lb", "lb", "d2/f.txt"),
        ("a.txt", "a.txt", "a.txt"),
        ("moved.txt", "moved.txt", "moved.txt"),
    ]);
    let body = format!(
        "*** Delete File: {la}\n*** Add File: {la}\n+fresh\n{second}\n{third}\n*** Update File: {a}\n*** Move to: {moved}\n@@\n-old\n+moved",
        la = layout.path("la").display(),
        second = update(&layout.path("lb")),
        third = update(&layout.path("lb")).replace("-old\n+new", "-new\n+newer"),
        a = layout.path("a.txt").display(),
        moved = layout.path("moved.txt").display(),
    );

    let plan = plan_with(&patch(&body), None, fixed).unwrap();
    let applied = plan.commit().unwrap();

    assert!(
        !fs::symlink_metadata(layout.path("la"))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(layout.read("la"), "fresh\n");
    assert_eq!(layout.read("d1/f.txt"), "old\n");
    assert_eq!(layout.read("d2/f.txt"), "newer\n");
    assert_eq!(layout.read("moved.txt"), "moved\n");
    assert!(!layout.path("a.txt").exists());
    assert_eq!(applied.changes.len(), 3, "{applied:?}");
    let asked = layout.log.lock().unwrap().asked.clone();
    for (input, role, location) in [
        ("la", TargetRole::Entry, "la"),
        ("la", TargetRole::Content, "d1/f.txt"),
        // the link this patch removed: the file is written at its own entry
        ("la", TargetRole::Entry, "la"),
        ("lb", TargetRole::Content, "d2/f.txt"),
        ("a.txt", TargetRole::Entry, "a.txt"),
        ("moved.txt", TargetRole::Content, "moved.txt"),
    ] {
        let wanted = (layout.path(input), role, layout.path(location));
        assert!(asked.contains(&wanted), "{wanted:?} in {asked:#?}");
    }
}

#[test]
fn a_path_chained_through_a_link_the_patch_removed_is_not_taken_for_another_path() {
    // `lc` leads to `la`, which an earlier hunk removes: `la` is not what the
    // caller fixed for `lc`, whose file is d1/f.txt.
    let layout = layout();
    symlink(layout.path("la"), layout.path("lc")).unwrap();
    let fixed = layout.fixing(&[("la", "la", "d1/f.txt"), ("lc", "lc", "d1/f.txt")]);
    let body = format!(
        "*** Delete File: {}\n*** Add File: {}\n+fresh",
        layout.path("la").display(),
        layout.path("lc").display()
    );

    let error = plan_with(&patch(&body), None, fixed).unwrap_err();

    let (path, location) = changed(error);
    assert_eq!((path, location), (layout.path("lc"), layout.path("la")));
    layout.untouched();
}
