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
    let mut session = f.prepare(&mut || Ok(())).unwrap();
    let script = r#"
        $ErrorActionPreference='Stop'
        if ([Console]::ReadLine() -ne 'ready') { exit 13 }
        if ([IO.File]::ReadAllText([IO.Path]::Combine([Environment]::CurrentDirectory,'data.txt')) -ne 'original') { exit 14 }
        [Console]::Out.Write('x' * 131072)
        [Console]::Error.Write('e' * 131072)
        [Console]::Out.Write('done')
    "#;
    let Pipes {
        mut input,
        output,
        error,
        group,
    } = session.start(script.as_ref()).unwrap();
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
    session.retire().unwrap().cleanup.unwrap();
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
    assert_eq!(out.len(), 131076);
    assert!(out.ends_with(b"done"));
    assert_eq!(err, vec![b'e'; 131072]);
    f.clean();
}

#[test]
fn dropping_a_running_owner_terminates_the_job_despite_an_external_control_clone() {
    let f = Fixture::new();
    let mut session = f.prepare(&mut || Ok(())).unwrap();
    let pipes = session
        .start("[Threading.Thread]::Sleep(30000)".as_ref())
        .unwrap();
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
