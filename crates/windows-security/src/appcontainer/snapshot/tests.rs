use super::*;

struct Fixture {
    _temp: tempfile::TempDir,
    parent: PathBuf,
    root: PathBuf,
    id: Object,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("stages");
        crate::create_private(&parent).unwrap();
        let root = temp.path().join("試行 project");
        fs::create_dir_all(root.join("sub folder")).unwrap();
        fs::write(root.join("sub folder").join("日本語.txt"), "確認").unwrap();
        fs::write(root.join("data"), "file").unwrap();
        let id = identity(&relative::open_root(&root).unwrap()).unwrap();
        Self {
            _temp: temp,
            parent,
            root,
            id,
        }
    }
    fn prepare(&self, cwd: &str, limits: Limits, check: Check<'_>) -> io::Result<Project> {
        Project::prepare(
            &self.parent,
            &self.root,
            self.id,
            Path::new(cwd),
            limits,
            check,
        )
    }
    fn clean(&self) {
        assert_eq!(
            fs::read_dir(&self.parent).unwrap().count(),
            0,
            "no partial stage survives"
        );
    }
}

#[test]
fn nested_path_is_selected_inside_new_read_only_objects() {
    let f = Fixture::new();
    let project = f
        .prepare("sub folder", Limits::default(), &mut || Ok(()))
        .unwrap();
    let stage = &project.stage;
    assert_eq!(stage.cwd, stage.workspace.join("sub folder"));
    assert_eq!(
        fs::read_to_string(stage.cwd.join("日本語.txt")).unwrap(),
        "確認"
    );
    fs::write(f.root.join("data"), "next").unwrap();
    assert_eq!(
        fs::read_to_string(stage.workspace.join("data")).unwrap(),
        "file"
    );
    drop(project);
    f.clean();
}

#[test]
fn per_tree_budgets_and_relative_cwd_are_enforced_without_residue() {
    let f = Fixture::new();
    for limit in [
        Limits {
            entries: 2,
            ..Limits::default()
        },
        Limits {
            bytes: 9,
            ..Limits::default()
        },
        Limits {
            depth: 0,
            ..Limits::default()
        },
    ] {
        assert!(f.prepare("", limit, &mut || Ok(())).is_err());
        f.clean();
    }
    for path in [r"..\stages", r"C:\", "data", "missing", "sub folder:alt"] {
        assert!(f.prepare(path, Limits::default(), &mut || Ok(())).is_err());
        f.clean();
    }
}

#[test]
fn pins_reject_overlapping_roots_and_replaced_source() {
    let f = Fixture::new();
    let nested = f.root.join("private");
    crate::create_private(&nested).unwrap();
    assert!(
        Project::prepare(
            &nested,
            &f.root,
            f.id,
            Path::new(""),
            Limits::default(),
            &mut || Ok(())
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(&nested).unwrap().count(), 0);
    fs::rename(&f.root, f.root.with_extension("old")).unwrap();
    fs::create_dir(&f.root).unwrap();
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
}

#[test]
fn active_writers_hard_links_and_alternate_streams_are_refused() {
    let f = Fixture::new();
    let data = f.root.join("data");
    let writer = File::options().write(true).open(&data).unwrap();
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
    drop(writer);
    let alias = f.root.join("alias");
    fs::hard_link(&data, &alias).unwrap();
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
    fs::remove_file(alias).unwrap();
    fs::write(f.root.join("data:private"), "unrelated stream").unwrap();
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
}

#[test]
fn concurrent_tree_change_is_detected_and_copy_cancellation_is_bounded() {
    let f = Fixture::new();
    let path = f.root.join("data");
    fs::write(&path, vec![0u8; 1024 * 1024]).unwrap();
    let mut visited = 0;
    let interrupted = f.prepare("", Limits::default(), &mut || {
        visited += 1;
        if visited == 8 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    });
    assert!(matches!(interrupted,Err(error) if error.kind()==io::ErrorKind::Interrupted));
    f.clean();
    let mut changed = false;
    let stale = f.prepare("", Limits::default(), &mut || {
        if !changed && File::options().write(true).open(&path).is_err() {
            changed = true;
            fs::write(f.root.join("added"), "unexpected")?;
        }
        Ok(())
    });
    assert!(changed && stale.is_err());
    f.clean();
}
