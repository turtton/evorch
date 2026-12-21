//! The CI runner supplies the verified Microsoft-target rustfmt files from
//! the pinned Rust toolchain. No invocation uses a rustup shim or host PATH.
use super::*;
use std::time::Instant;

fn prepare(
    f: &Fixture,
    folder: &Path,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<Session> {
    let mut invocation = Invocation::check_formatter(folder.to_owned());
    invocation.allow_project_edits();
    assert!(invocation.requires_project());
    assert!(invocation.requires_pipes());
    Session::prepare(
        &f.parent.canonicalize()?,
        &f.project,
        crate::identity(&crate::relative::open_root(&f.project)?)?,
        Path::new("日本語"),
        invocation,
        None,
        check,
    )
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
}

#[test]
fn isolated_rustfmt_checks_the_snapshot_with_the_verified_driver() {
    let Some(base) = installed() else { return };
    let f = Fixture::new();
    let cwd = f.project.join("日本語");
    fs::write(cwd.join("rustfmt.toml"), b"not valid TOML").unwrap();
    fs::write(cwd.join(DRIVER), b"never load this file").unwrap();
    for (data, expected) in [("pub fn check() {}\n", 0), ("pub fn check(){ }\n", 1)] {
        let file = cwd.join("checked.rs");
        fs::write(&file, data).unwrap();
        let start = Instant::now();
        let mut session = prepare(&f, &base, &mut || Ok(())).unwrap();
        let staged = start.elapsed();
        let stage = &session.resources.as_ref().unwrap().project.stage;
        let config = stage.workspace.join("rustfmt.toml");
        assert_eq!(fs::metadata(&config).unwrap().len(), 0);
        assert!(fs::write(&config, "max_width = 1").is_err());
        assert!(fs::remove_file(&config).is_err());
        for name in ["rustfmt.exe", DRIVER] {
            let path = stage.workspace.join("formatter").join(name);
            assert!(fs::write(&path, b"changed").is_err());
            assert!(fs::remove_file(&path).is_err());
        }
        let Pipes {
            input,
            output,
            error,
            group,
        } = session.start().unwrap();
        drop(input);
        let drain = |reader: io::PipeReader| {
            thread::spawn(move || {
                let mut bytes = Vec::new();
                reader.take(65536).read_to_end(&mut bytes).unwrap();
                String::from_utf8_lossy(&bytes).into_owned()
            })
        };
        let stdout = drain(output);
        let stderr = drain(error);
        session.resume().unwrap();
        let code = session.wait(Duration::from_secs(30));
        let peak = group.peak_memory();
        let retired = session.retire_with_edits().unwrap();
        retired.process.cleanup.unwrap();
        assert!(retired.edit.unwrap().is_none());
        assert!(group.leader().is_none());
        let stdout = stdout.join().unwrap();
        let stderr = stderr.join().unwrap();
        eprintln!(
            "LPAC rustfmt: stage={staged:?}, total={:?}, peak={peak:?}",
            start.elapsed()
        );
        assert_eq!(code.unwrap(), expected, "{stdout} {stderr}");
        assert!(stderr.is_empty(), "{stderr}");
        if expected == 0 {
            assert!(stdout.is_empty());
        } else {
            assert!(stdout.contains("+pub fn check() {}"), "{stdout}");
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), data);
        f.clean();
    }
}

#[test]
fn formatter_paths_are_readable_in_the_restricted_process() {
    use crate::appcontainer::{process::Program, tests::fixture};

    let Some(base) = installed() else { return };
    let f = Fixture::new();
    fs::write(f.project.join("日本語/checked.rs"), "pub fn check() {}\n").unwrap();
    let session = prepare(&f, &base, &mut || Ok(())).unwrap();
    let resources = session.resources.as_ref().unwrap();
    let stage = &resources.project.stage;
    let Program::Executable(_, args) = resources.command.first.program() else {
        panic!("unexpected rustfmt invocation")
    };
    let config = args
        .windows(2)
        .find(|pair| pair[0] == "--config-path")
        .unwrap();
    let mut paths = Vec::new();
    for (name, arg) in [
        ("host-config", &config[1]),
        ("host-input", args.last().unwrap()),
    ] {
        let path = stage.cwd.join(arg);
        fixture::formatter_paths::probe(name, &path);
        path.canonicalize().expect("host can resolve staged name");
        paths.push(arg.to_str().unwrap().to_owned());
        paths.push(fixture::formatter_paths::file_id(&path));
    }
    let report = fixture::direct(stage, "formatter-inputs", &paths);
    for line in report.lines().filter(|line| line.starts_with("formatter-")) {
        eprintln!("{line}");
    }
    // The probe's extra image is outside both the snapshot and scratch.
    let dir = stage.workspace.parent().unwrap().join("fixture bin");
    fs::remove_file(dir.join("fixture.exe")).unwrap();
    fs::remove_file(dir.join("params")).unwrap();
    fs::remove_dir(dir).unwrap();
    fs::remove_file(stage.scratch.join("fixture.pid")).unwrap();
    session.retire().unwrap().cleanup.unwrap();
    f.clean();
    for what in ["config", "input"] {
        for op in ["exists", "metadata", "canonical", "read", "read-canonical"] {
            assert!(
                report.contains(&format!("formatter-{what}-{op}=ok")),
                "{what} {op}"
            );
        }
    }
}
