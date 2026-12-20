use super::*;
use crate::appcontainer::Verifier;
use std::{collections::BTreeMap, sync::Arc};

const IMAGE: &str = "日本語/verify tool.exe";
const ARGS: &[&str] = &["two words", "", "文字"];

fn plan(f: &Fixture, args: &[&str]) -> Arc<Verifier> {
    let protected = BTreeMap::from([(
        PathBuf::from(IMAGE),
        fs::read(f.project.join(IMAGE)).unwrap(),
    )]);
    let mut files = protected.clone();
    for p in [
        "日本語/data.txt",
        "answer.txt",
        ".gitignore",
        "verify.sh",
        "planted.dll",
    ] {
        files.insert(PathBuf::from(p), fs::read(f.project.join(p)).unwrap());
    }
    let entries = files
        .iter()
        .map(|(path, bytes)| (path.as_path(), Some(bytes.as_slice())))
        .chain([(Path::new("日本語"), None), (Path::new("empty"), None)]);
    let args = std::iter::once("--benchmark-fixture")
        .chain(args.iter().copied())
        .map(String::from)
        .collect::<Vec<_>>();
    Arc::new(Verifier::bind("./日本語/verify tool.exe", &args, &protected, entries).unwrap())
}

fn fixture(image: &[u8]) -> Fixture {
    let f = Fixture::new();
    fs::create_dir(f.project.join("empty")).unwrap();
    fs::write(f.project.join(IMAGE), image).unwrap();
    fs::write(f.project.join(".gitignore"), b"ignored.txt\n").unwrap();
    fs::write(f.project.join("answer.txt"), b"good").unwrap();
    fs::write(f.project.join("verify.sh"), b"test ! -e target/poison\n").unwrap();
    // Plant a valid library as ordinary input. Test an actual loader
    // mapping, not just failure to load an invalid PE image.
    fs::write(
        f.project.join("planted.dll"),
        fs::read(
            crate::executable::system_directory()
                .unwrap()
                .join("version.dll"),
        )
        .unwrap(),
    )
    .unwrap();
    f
}

fn prepare(
    f: &Fixture,
    plan: &Arc<Verifier>,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<Session> {
    let mut invocation = Invocation::verifier(plan.clone());
    invocation.allow_project_edits();
    Session::prepare(
        &f.parent,
        &f.project,
        crate::identity(&crate::relative::open_root(&f.project)?)?,
        Path::new(""),
        invocation,
        None,
        check,
    )
}

#[test]
fn verifier_refuses_changed_bytes_or_membership_and_cleans_interrupted_preparation() {
    let f = fixture(b"inert");
    let plan = plan(&f, ARGS);
    for p in [IMAGE, "answer.txt", "extra", "planted.dll"] {
        let path = f.project.join(p);
        let original = fs::read(&path).ok();
        fs::write(&path, "other").unwrap();
        assert!(prepare(&f, &plan, &mut || Ok(())).is_err(), "{p}");
        f.clean();
        fs::remove_file(&path).unwrap();
        if let Some(bytes) = original {
            assert!(prepare(&f, &plan, &mut || Ok(())).is_err(), "{p}");
            f.clean();
            fs::write(path, bytes).unwrap();
        }
    }
    let dir = f.project.join("empty");
    fs::remove_dir(&dir).unwrap();
    assert!(prepare(&f, &plan, &mut || Ok(())).is_err());
    fs::write(&dir, "").unwrap();
    assert!(prepare(&f, &plan, &mut || Ok(())).is_err());
    fs::remove_file(&dir).unwrap();
    fs::create_dir(&dir).unwrap();
    let interrupted = prepare(&f, &plan, &mut || {
        if fs::read_dir(&f.parent)?
            .next()
            .transpose()?
            .is_some_and(|entry| {
                entry
                    .path()
                    .join("workspace/verifier-bin/verify.exe")
                    .exists()
            })
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    });
    assert!(matches!(interrupted, Err(err) if err.kind() == io::ErrorKind::Interrupted));
    f.clean();
    let session = prepare(&f, &plan, &mut || Ok(())).unwrap();
    let stage = &session.resources.as_ref().unwrap().project.stage;
    let installed = stage.workspace.join("verifier-bin/verify.exe");
    assert_eq!(fs::read(&installed).unwrap(), b"inert");
    assert!(fs::write(&installed, b"replacement").is_err());
    assert!(fs::remove_file(&installed).is_err());
    assert!(stage.edits.is_none());
    session.retire().unwrap().cleanup.unwrap();
    f.clean();
}

#[test]
fn verifier_runs_the_bound_program_with_data_only_input_and_reaps_timeouts() {
    let Some(image) = std::env::var_os("EVORCH_TEST_CHECKER") else {
        assert!(
            std::env::var_os("EVORCH_TEST_GIT_WORKER").is_none(),
            "missing verifier fixture"
        );
        return;
    };
    let f = fixture(&fs::read(image).unwrap());
    for (answer, code) in [("good", 0), ("bad", 7)] {
        fs::write(f.project.join("answer.txt"), answer).unwrap();
        let plan = plan(&f, ARGS);
        let start = std::time::Instant::now();
        let mut session = prepare(&f, &plan, &mut || Ok(())).unwrap();
        let staged = start.elapsed();
        assert!(session.start_terminal(80, 24).is_err());
        let Pipes {
            input,
            mut output,
            mut error,
            group,
        } = session.start().unwrap();
        drop(input);
        session.resume().unwrap();
        let actual = session.wait(Duration::from_secs(15)).unwrap();
        let retired = session.retire_with_edits().unwrap();
        retired.process.cleanup.unwrap();
        assert!(retired.edit.unwrap().is_none());
        assert!(group.leader().is_none());
        let mut stdout = String::new();
        let mut stderr = String::new();
        output.read_to_string(&mut stdout).unwrap();
        error.read_to_string(&mut stderr).unwrap();
        assert_eq!(actual, code, "{stdout}\n{stderr}");
        assert!(stdout.contains("loader-denied"));
        assert_eq!(stdout.contains("verified"), code == 0);
        eprintln!("Verifier staged in {staged:?}, total {:?}", start.elapsed());
        f.clean();
    }
    let mut session = prepare(&f, &plan(&f, &["--wait"]), &mut || Ok(())).unwrap();
    let pipes = session.start().unwrap();
    let leader = pipes.group.leader().unwrap();
    session.resume().unwrap();
    assert_eq!(
        session.wait(Duration::from_millis(100)).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    session.retire().unwrap().cleanup.unwrap();
    assert!(crate::job::has_exited(leader).unwrap());
    assert!(pipes.group.leader().is_none());
    f.clean();
}
