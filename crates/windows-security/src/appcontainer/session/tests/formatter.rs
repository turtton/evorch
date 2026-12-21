//! The CI runner supplies the verified Microsoft-target rustfmt files from
//! the pinned Rust toolchain. Check staging separately from process access.
use super::*;
use crate::appcontainer::shell::{Image, formatter};

fn prepare(
    f: &Fixture,
    folder: &Path,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<(Session, Image)> {
    let workspace = crate::identity(&crate::relative::open_root(&f.project)?)?;
    let session = f.prepare("type checked.rs", &mut || Ok(()))?;
    let stage = &session.resources.as_ref().unwrap().project.stage;
    match formatter::pin(stage, folder, workspace, check) {
        Ok(image) => Ok((session, image)),
        Err(error) => {
            session.retire()?.cleanup?;
            Err(error)
        }
    }
}

fn installed() -> Option<PathBuf> {
    let path = std::env::var_os("EVORCH_TEST_RUSTFMT").map(PathBuf::from);
    assert!(path.is_some() || std::env::var_os("GITHUB_ACTIONS").is_none());
    path
}

const DRIVER: &str = "rustc_driver-9cc664dca72b379e.dll";

#[test]
fn formatter_rejects_incomplete_or_changed_libraries_and_cleans_interrupted_copies() {
    let Some(base) = installed() else { return };
    let f = Fixture::new();
    // TEMP on hosted Windows can contain a short name. Use the full
    // path so the test reaches staged authentication, not alias rejection.
    let dir = f._dir.path().canonicalize().unwrap().join("formatter");
    crate::create_private(&dir).unwrap();
    fs::write(f.project.join("日本語/checked.rs"), "fn main() {}\n").unwrap();
    fs::copy(base.join("rustfmt.exe"), dir.join("rustfmt.exe")).unwrap();
    assert!(prepare(&f, &dir, &mut || Ok(())).is_err());
    f.clean();
    let duplicate = dir.join(DRIVER);
    fs::File::create(&duplicate)
        .unwrap()
        .set_len(fs::metadata(base.join(DRIVER)).unwrap().len())
        .unwrap();
    let failure = prepare(&f, &dir, &mut || Ok(())).err().unwrap();
    assert!(
        failure.to_string().contains("does not match this build"),
        "{failure}"
    );
    f.clean();
    fs::write(dir.join("side.dll"), b"extra").unwrap();
    assert!(prepare(&f, &dir, &mut || Ok(())).is_err());
    f.clean();
    fs::remove_file(dir.join("side.dll")).unwrap();
    fs::hard_link(&duplicate, f._dir.path().join("alias.dll")).unwrap();
    assert!(prepare(&f, &dir, &mut || Ok(())).is_err());
    f.clean();
    let mut copying = false;
    let mut cancel = || {
        if let Some(stage) = fs::read_dir(&f.parent)?.next().transpose()? {
            let dest = stage.path().join("workspace/formatter").join(DRIVER);
            if dest.try_exists()? {
                // Observe one chunk boundary, then interrupt the next.
                if copying {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                copying = true;
            }
        }
        Ok(())
    };
    let result = prepare(&f, &base, &mut cancel);
    assert!(copying && matches!(result, Err(e) if e.kind() == io::ErrorKind::Interrupted));
    f.clean();
    let (session, image) = prepare(&f, &base, &mut || Ok(())).unwrap();
    let stage = &session.resources.as_ref().unwrap().project.stage;
    for name in ["rustfmt.exe", DRIVER] {
        let file = stage.workspace.join("formatter").join(name);
        assert!(file.is_file());
        assert!(fs::write(&file, b"changed").is_err());
        assert!(fs::remove_file(&file).is_err());
    }
    drop(image);
    session.retire().unwrap().cleanup.unwrap();
    f.clean();
}

#[test]
fn formatter_paths_are_readable_in_the_restricted_process() {
    use crate::appcontainer::tests::fixture;

    let f = Fixture::new();
    fs::write(f.project.join("日本語/checked.rs"), "pub fn check() {}\n").unwrap();
    fs::write(f.project.join("rustfmt.toml"), b"").unwrap();
    let session = f.prepare("type checked.rs", &mut || Ok(())).unwrap();
    let stage = &session.resources.as_ref().unwrap().project.stage;
    let root =
        crate::installation::Directory::pin(&stage.workspace.canonicalize().unwrap()).unwrap();
    assert_eq!(
        crate::identity(root.handle()).unwrap(),
        crate::identity(&stage.snapshot).unwrap()
    );
    let config = root.dos_path().unwrap().join("rustfmt.toml");
    let mut paths = Vec::new();
    for (name, arg) in [
        ("host-config", config.as_path()),
        ("host-input", Path::new("checked.rs")),
    ] {
        let path = stage.cwd.join(arg);
        let resolved =
            fixture::formatter_paths::probe(name, &path).expect("host can resolve staged name");
        assert_eq!(
            fixture::formatter_paths::file_id(&path),
            fixture::formatter_paths::file_id(&resolved)
        );
        paths.push(arg.to_str().unwrap().to_owned());
        paths.push(fixture::formatter_paths::file_id(&path));
    }
    let report = fixture::direct(stage, "formatter-inputs", &paths);
    drop(root);
    // The probe's extra image is outside both the snapshot and scratch.
    let dir = stage.workspace.parent().unwrap().join("fixture bin");
    fs::remove_file(dir.join("fixture.exe")).unwrap();
    fs::remove_file(dir.join("params")).unwrap();
    fs::remove_dir(dir).unwrap();
    fs::remove_file(stage.scratch.join("fixture.pid")).unwrap();
    session.retire().unwrap().cleanup.unwrap();
    f.clean();
    for name in ["config", "input", "cwd", "scratch"] {
        assert!(
            report.contains(&format!("formatter-{name}-nt=ok")),
            "{report}"
        );
    }
    for name in ["config", "input"] {
        assert!(
            report.contains(&format!("formatter-{name}-read=ok")),
            "{report}"
        );
    }
}
