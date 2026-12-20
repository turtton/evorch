use super::*;
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    thread,
};

struct Fixture {
    _dir: tempfile::TempDir,
    parent: PathBuf,
    project: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("stages");
        let project = temp.path().join("workspace");
        crate::create_private(&parent).unwrap();
        fs::create_dir_all(project.join("日本語")).unwrap();
        fs::write(project.join("日本語/data.txt"), "original").unwrap();
        Self {
            _dir: temp,
            parent,
            project,
        }
    }

    fn prepare(&self, check: &mut dyn FnMut() -> io::Result<()>) -> io::Result<Session> {
        let expected = crate::identity(&crate::relative::open_root(&self.project)?)?;
        Session::prepare(
            &self.parent,
            &self.project,
            expected,
            Path::new("日本語"),
            check,
        )
    }

    fn clean(&self) {
        assert_eq!(fs::read_dir(&self.parent).unwrap().count(), 0);
        assert_eq!(
            fs::read(self.project.join("日本語/data.txt")).unwrap(),
            b"original"
        );
    }
}

#[test]
fn session_cancellation_never_resumes_a_suspended_child() {
    let f = Fixture::new();
    let mut calls = 0;
    let failed = f.prepare(&mut || {
        calls += 1;
        if calls < 4 {
            Ok(())
        } else {
            Err(io::ErrorKind::Interrupted.into())
        }
    });
    assert!(matches!(failed,Err(e) if e.kind()==io::ErrorKind::Interrupted));
    f.clean();
    let mut session = f.prepare(&mut || Ok(())).unwrap();
    assert!(session.resume().is_err());
    let pipes = session.start("exit 1".as_ref()).unwrap();
    let leader = pipes.group.leader().unwrap();
    assert!(session.start("exit 0".as_ref()).is_err());
    drop(session);
    assert!(crate::job::has_exited(leader).unwrap());
    assert!(pipes.group.leader().is_none());
    f.clean();
}

#[test]
fn registered_snapshot_provides_independent_full_duplex_pipes() {
    let f = Fixture::new();
    fs::write(f.project.join("日本語/out.txt"), vec![b'x'; 131072]).unwrap();
    fs::write(f.project.join("日本語/err.txt"), vec![b'e'; 131072]).unwrap();
    let before = std::time::Instant::now();
    let mut session = f.prepare(&mut || Ok(())).unwrap();
    let staged = before.elapsed();
    let script =
        "set /p answer=&&set answer&&type data.txt&&type out.txt&&type err.txt 1>&2&&echo done";
    let Pipes {
        mut input,
        output,
        error,
        group,
    } = session.start(script.as_ref()).unwrap();
    let started = before.elapsed();
    let drain = |reader: io::PipeReader| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            reader.take(512 * 1024).read_to_end(&mut bytes).unwrap();
            bytes
        })
    };
    let stdout = drain(output);
    let stderr = drain(error);
    session.resume().unwrap();
    assert!(session.resume().is_err());
    let write = input.write_all(b"ready\r\n");
    drop(input);
    let code = session.wait(Duration::from_secs(30));
    let exited = before.elapsed();
    session.retire().unwrap().cleanup.unwrap();
    eprintln!(
        "LPAC stage {staged:?}, start {:?}, run {:?}, retire {:?}",
        started - staged,
        exited - started,
        before.elapsed() - exited
    );
    assert!(group.leader().is_none());
    let out = stdout.join().unwrap();
    let err = stderr.join().unwrap();
    assert_eq!(
        code.unwrap(),
        0,
        "{}",
        String::from_utf8_lossy(&err[..err.len().min(512)])
    );
    write.unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(
        text,
        format!("answer=ready\r\noriginal{}done\r\n", "x".repeat(131072))
    );
    assert_eq!(err, vec![b'e'; 131072]);
    f.clean();
}

#[test]
fn dropping_a_running_owner_terminates_the_job_despite_an_external_control_clone() {
    let f = Fixture::new();
    let mut session = f.prepare(&mut || Ok(())).unwrap();
    let pipes = session.start("set /p answer=".as_ref()).unwrap();
    let leader = pipes.group.leader().unwrap();
    session.resume().unwrap();
    assert!(matches!(session.wait(Duration::ZERO),Err(e) if e.kind()==io::ErrorKind::TimedOut));
    drop(session);
    assert!(crate::job::has_exited(leader).unwrap());
    assert!(pipes.group.leader().is_none());
    f.clean();
}

#[test]
fn workspace_cleanup_failure_does_not_erase_confirmed_process_retirement() {
    let f = Fixture::new();
    let mut session = f.prepare(&mut || Ok(())).unwrap();
    // Keep an ordinary directory pin that denies DELETE even after the
    // session releases its own handles. Do not race a cleanup timer.
    let blocked = session
        .resources
        .as_ref()
        .unwrap()
        .project
        .stage
        .snapshot
        .try_clone()
        .unwrap();
    let pipes = session.start("exit 0".as_ref()).unwrap();
    let leader = pipes.group.leader().unwrap();
    let retired = session.retire().unwrap();
    assert!(retired.cleanup.is_err());
    assert!(pipes.group.leader().is_none());
    assert!(crate::job::has_exited(leader).unwrap());
    drop(blocked);
}

#[test]
fn retirement_removes_nested_objects_created_with_the_verified_default_owner() {
    let f = Fixture::new();
    let mut session = f.prepare(&mut || Ok(())).unwrap();
    let scratch = session
        .resources
        .as_ref()
        .unwrap()
        .project
        .stage
        .scratch
        .clone();
    let script = r#"md "%EVORCH_SCRATCH%\group"&&echo ready>"%EVORCH_SCRATCH%\group\output.txt""#;
    let pipes = session.start(script.as_ref()).unwrap();
    session.resume().unwrap();
    assert_eq!(session.wait(Duration::from_secs(30)).unwrap(), 0);
    drop(pipes);
    let nested = scratch.join("group");
    assert_eq!(
        fs::read_to_string(nested.join("output.txt"))
            .unwrap()
            .trim(),
        "ready"
    );
    let dir = crate::relative::open_root(&nested).unwrap();
    let strict = crate::relative::Removal::open(&dir, Path::new("output.txt")).is_ok();
    drop(dir);
    eprintln!(
        "LPAC scratch strict owner={strict} verified elevated default={}",
        session.scratch_owner.is_some()
    );
    assert!(strict || session.scratch_owner.is_some());
    session.retire().unwrap().cleanup.unwrap();
    f.clean();
}
