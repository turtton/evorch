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

    fn prepare(
        &self,
        command: &str,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Session> {
        let expected = crate::identity(&crate::relative::open_root(&self.project)?)?;
        Session::prepare(
            &self.parent,
            &self.project,
            expected,
            Path::new("日本語"),
            Invocation::parse(command.into())?,
            None,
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
fn explicit_workspace_image_is_pinned_to_the_selected_copy() {
    let f = Fixture::new();
    let sub = f.project.join("日本語/bin");
    fs::create_dir(&sub).unwrap();
    let source = sub.join("standalone program.exe");
    fs::write(&source, b"inert").unwrap();
    let script = r#"".\bin\standalone program.exe""#;
    for bad in [
        r".\bin\missing.exe",
        r".\bin\STANDA~1.EXE",
        r#"".\Bin\standalone program.exe""#,
        r#"".\bin\Standalone program.exe""#,
    ] {
        assert!(f.prepare(bad, &mut || Ok(())).is_err(), "{bad}");
        f.clean();
    }
    let mut cancel = || {
        // Cancel after the destination is created while copying the file.
        let path = fs::read_dir(&f.parent)?.next().transpose()?;
        if path.is_some_and(|p| {
            p.path()
                .join("workspace/日本語/bin/standalone program.exe")
                .exists()
        }) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    };
    let result = f.prepare(script, &mut cancel);
    assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::Interrupted));
    f.clean();
    let session = f.prepare(script, &mut || Ok(())).unwrap();
    let staged = session
        .resources
        .as_ref()
        .unwrap()
        .project
        .stage
        .cwd
        .join("bin/standalone program.exe");
    fs::write(&source, b"changed").unwrap();
    assert_eq!(fs::read(&staged).unwrap(), b"inert");
    assert!(fs::remove_file(&staged).is_err());
    assert!(fs::write(&staged, b"replacement").is_err());
    drop(session);
    f.clean();
    fs::hard_link(&source, sub.join("second.exe")).unwrap();
    assert!(f.prepare(script, &mut || Ok(())).is_err());
    f.clean();
}

#[test]
fn each_pipeline_executable_is_bound_to_its_own_staged_copy() {
    let f = Fixture::new();
    let cwd = f.project.join("日本語");
    fs::create_dir(cwd.join("bin")).unwrap();
    let first = "bin/standalone program.exe";
    let second = "second.exe";
    fs::write(cwd.join(first), b"first").unwrap();
    fs::write(cwd.join(second), b"second").unwrap();
    let expected = crate::identity(&crate::relative::open_root(&f.project).unwrap()).unwrap();
    let prepare = |script: &str| {
        Session::prepare(
            &f.parent,
            &f.project,
            expected,
            Path::new("日本語"),
            Invocation::shell(script.into())?,
            None,
            &mut || Ok(()),
        )
    };
    let pipeline = |end: &str| {
        format!(r#"type data.txt | argv ["./{first}"] | argv ["./{second}"] | argv ["./{end}"]"#)
    };
    for bad in [
        "missing.exe",
        "Second.exe",
        "bin/STANDA~1.EXE",
        "Bin/standalone program.exe",
    ] {
        assert!(prepare(&pipeline(bad)).is_err(), "{bad}");
        f.clean();
    }
    let script = pipeline(first);
    let stream = cwd.join("second.exe:extra");
    fs::write(&stream, b"other").unwrap();
    assert!(prepare(&script).is_err());
    f.clean();
    fs::remove_file(&stream).unwrap();
    let alias = f._dir.path().join("alias");
    fs::hard_link(cwd.join(second), &alias).unwrap();
    assert!(prepare(&script).is_err());
    f.clean();
    fs::remove_file(alias).unwrap();

    let mut session = prepare(&script).unwrap();
    let stage = &mut session.resources.as_mut().unwrap().project.stage;
    let id = |name| Some(crate::identity(&fs::File::open(stage.cwd.join(name)).unwrap()).unwrap());
    let (a, b) = (id(first), id(second));
    assert_ne!(a, b);
    assert_eq!(stage.selected_images, [None, a, b, a]);
    for name in [first, second] {
        let path = stage.cwd.join(name);
        let original = fs::read(&path).unwrap();
        fs::write(cwd.join(name), b"changed").unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(fs::write(&path, b"replacement").is_err());
        assert!(fs::remove_file(&path).is_err());
    }
    // Keep the first slot valid. An incorrect identity late in the plan
    // must reject the complete invocation before any process can start.
    stage.selected_images.swap(2, 3);
    assert!(
        Invocation::shell(script)
            .unwrap()
            .pin(stage, expected, &mut || Ok(()))
            .is_err()
    );
    stage.selected_images.swap(2, 3);
    drop(session);
    f.clean();
}

#[test]
fn session_cancellation_never_resumes_a_suspended_child() {
    let f = Fixture::new();
    let mut calls = 0;
    let failed = f.prepare("exit 1", &mut || {
        calls += 1;
        if calls < 4 {
            Ok(())
        } else {
            Err(io::ErrorKind::Interrupted.into())
        }
    });
    assert!(matches!(failed,Err(e) if e.kind()==io::ErrorKind::Interrupted));
    f.clean();
    let mut session = f.prepare("exit 1", &mut || Ok(())).unwrap();
    assert!(session.resume().is_err());
    let pipes = session.start().unwrap();
    let leader = pipes.group.leader().unwrap();
    assert!(session.start().is_err());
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
    let script =
        "set /p answer=&&set answer&&type data.txt&&type out.txt&&type err.txt 1>&2&&echo done";
    let mut session = f.prepare(script, &mut || Ok(())).unwrap();
    let staged = before.elapsed();
    let Pipes {
        mut input,
        output,
        error,
        group,
    } = session.start().unwrap();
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
    let mut session = f.prepare("set /p answer=", &mut || Ok(())).unwrap();
    let pipes = session.start().unwrap();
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
    let mut session = f.prepare("exit 0", &mut || Ok(())).unwrap();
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
    let pipes = session.start().unwrap();
    let leader = pipes.group.leader().unwrap();
    let retired = session.retire().unwrap();
    let error = retired.cleanup.unwrap_err().to_string();
    assert!(error.contains("open workspace directory"), "{error}");
    assert!(error.contains("os error 32"), "{error}");
    assert!(!error.contains(&f.parent.display().to_string()), "{error}");
    assert!(pipes.group.leader().is_none());
    assert!(crate::job::has_exited(leader).unwrap());
    drop(blocked);
}

#[test]
fn retirement_removes_nested_objects_created_with_the_verified_default_owner() {
    let f = Fixture::new();
    let script = r#"md "%EVORCH_SCRATCH%\group"&&echo ready>"%EVORCH_SCRATCH%\group\output.txt""#;
    let mut session = f.prepare(script, &mut || Ok(())).unwrap();
    let scratch = session
        .resources
        .as_ref()
        .unwrap()
        .project
        .stage
        .scratch
        .clone();
    let pipes = session.start().unwrap();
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

fn utility(f: &Fixture, script: &str) -> (u32, String) {
    let start = std::time::Instant::now();
    let mut session = f.prepare(script, &mut || Ok(())).unwrap();
    let staged = start.elapsed();
    let Pipes {
        input,
        mut output,
        mut error,
        group,
    } = session.start().unwrap();
    drop(input);
    let started = start.elapsed();
    session.resume().unwrap();
    // These fixed commands use only a few bytes of input and output.
    let code = session.wait(Duration::from_secs(15)).unwrap();
    let exited = start.elapsed();
    let mut bytes = Vec::new();
    output.read_to_end(&mut bytes).unwrap();
    error.read_to_end(&mut bytes).unwrap();
    session.retire().unwrap().cleanup.unwrap();
    assert!(group.leader().is_none());
    assert!(bytes.len() < 16_384);
    eprintln!(
        "LPAC utility stage {staged:?}, start {:?}, run {:?}, retire {:?}",
        started - staged,
        exited - started,
        start.elapsed() - exited
    );
    f.clean();
    (code, String::from_utf8_lossy(&bytes).into_owned())
}

#[test]
fn system_utilities_ignore_project_shadows_and_use_the_pinned_unicode_working_directory() {
    let f = Fixture::new();
    let cwd = f.project.join("日本語");
    for name in ["findstr.exe", "sort.exe", "fc.exe"] {
        fs::write(cwd.join(name), "not an executable").unwrap();
    }
    fs::write(cwd.join("test input.txt"), "zebra\r\nalpha\r\n").unwrap();
    fs::write(cwd.join("copy.txt"), "zebra\r\nalpha\r\n").unwrap();
    let mut failed = Vec::new();
    for (command, expected) in [
        (r#"findstr alpha "test input.txt""#, "alpha"),
        (r#"sort.exe "test input.txt""#, "alpha\r\nzebra"),
        (r#"FC "test input.txt" copy.txt"#, ""),
    ] {
        let (code, text) = utility(&f, command);
        if code != 0 || !text.contains(expected) {
            failed.push((command, code, text));
        }
    }
    assert!(
        failed.is_empty(),
        "system utility qualification failed: {failed:?}"
    );
}

#[test]
fn direct_read_is_confined_and_utility_waiting_on_stdin_can_be_retired() {
    let f = Fixture::new();
    let private = f._dir.path().join("private");
    crate::create_private(&private).unwrap();
    let secret = private.join("outside.txt");
    fs::write(&secret, "private-marker\r\n").unwrap();
    let (code, text) = utility(&f, &format!(r#"findstr marker "{}""#, secret.display()));
    assert_ne!(code, 0);
    assert!(!text.contains("private-marker"));
    let mut session = f.prepare("findstr marker", &mut || Ok(())).unwrap();
    let pipes = session.start().unwrap();
    let leader = pipes.group.leader().unwrap();
    session.resume().unwrap();
    assert!(
        matches!(session.wait(Duration::from_millis(100)), Err(error) if error.kind() == io::ErrorKind::TimedOut)
    );
    session.retire().unwrap().cleanup.unwrap();
    assert!(crate::job::has_exited(leader).unwrap());
    assert!(pipes.group.leader().is_none());
    f.clean();
}

#[test]
fn bare_directory_listing_prints_literal_names_once_without_expansion() {
    let f = Fixture::new();
    let cwd = f.project.join("日本語");
    let files = [
        "off",
        "a&echo INJECTED",
        "b %PATH%.txt",
        "exclamation!",
        "test (1).txt",
    ];
    for name in files {
        fs::write(cwd.join(name), b"").unwrap();
    }
    fs::create_dir(cwd.join("folder one")).unwrap();
    let mut expected = files.to_vec();
    expected.extend(["folder one", "data.txt"]);
    expected.sort_unstable();
    for command in ["DIR", "dir /B", "dir /b | sort"] {
        let (code, text) = utility(&f, command);
        assert_eq!(code, 0, "{command}: {text}");
        let mut names: Vec<_> = text.lines().collect();
        names.sort_unstable();
        assert_eq!(names, expected, "{command}");
    }
}

#[test]
fn a_pipeline_reports_an_error_in_any_stage_and_closes_all_input_ends() {
    let f = Fixture::new();
    fs::write(
        f.project.join("日本語/rows.txt"),
        "zebra\r\nbeta\r\nalpha\r\n",
    )
    .unwrap();
    for (command, expected) in [
        ("type rows.txt | findstr /i BETA", "beta"),
        ("findstr /v beta rows.txt | sort", "alpha\r\nzebra"),
        ("dir /b | findstr /i rows", "rows.txt"),
        ("type rows.txt | findstr /v beta | sort", "alpha\r\nzebra"),
        (
            "type rows.txt | findstr /v beta | sort | findstr /i ALPHA",
            "alpha",
        ),
    ] {
        let (code, text) = utility(&f, command);
        assert_eq!(code, 0, "{command}: {text}");
        assert_eq!(text.trim(), expected, "{command}");
    }
    // SORT succeeds with an empty stream, but the missing input is an
    // upstream error. A downstream no-match is also a nonzero exit.
    for command in [
        "type missing.txt | sort",
        "type rows.txt | findstr missing",
        "type rows.txt | findstr missing | sort",
    ] {
        let (code, text) = utility(&f, command);
        assert_ne!(code, 0, "{command}: {text}");
    }
    let mut session = f
        .prepare(
            "findstr data | sort | findstr /v missing | sort",
            &mut || Ok(()),
        )
        .unwrap();
    let pipes = session.start().unwrap();
    let leader = pipes.group.leader().unwrap();
    session.resume().unwrap();
    assert!(
        matches!(session.wait(Duration::from_millis(100)),Err(e) if e.kind()==io::ErrorKind::TimedOut)
    );
    pipes.group.terminate();
    session.retire().unwrap().cleanup.unwrap();
    assert!(crate::job::has_exited(leader).unwrap());
    assert!(pipes.group.leader().is_none());
    f.clean();
}

#[test]
fn intermediate_output_larger_than_the_pipe_buffer_is_drained_while_running() {
    let f = Fixture::new();
    let input = "kept\r\nremoved\r\n".repeat(16384);
    fs::write(f.project.join("日本語/rows.txt"), input).unwrap();
    for command in [
        "type rows.txt | findstr kept",
        "type rows.txt | findstr kept | findstr /v removed | findstr /i KEPT",
    ] {
        let before = std::time::Instant::now();
        let mut session = f.prepare(command, &mut || Ok(())).unwrap();
        let staged = before.elapsed();
        let Pipes {
            input,
            output,
            error,
            group,
        } = session.start().unwrap();
        let started = before.elapsed();
        drop(input);
        let drain = |pipe: io::PipeReader| {
            thread::spawn(move || {
                let mut data = Vec::new();
                pipe.take(512 * 1024).read_to_end(&mut data).unwrap();
                data
            })
        };
        let stdout = drain(output);
        let stderr = drain(error);
        session.resume().unwrap();
        let code = session.wait(Duration::from_secs(30));
        let exited = before.elapsed();
        session.retire().unwrap().cleanup.unwrap();
        eprintln!(
            "LPAC pipeline {command}: stage {staged:?}, start {:?}, run {:?}, retire {:?}",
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
        assert!(err.is_empty());
        assert!(
            out == "kept\r\n".repeat(16384).as_bytes(),
            "{} output bytes",
            out.len()
        );
        f.clean();
    }
}

#[test]
fn terminal_refuses_a_pipeline_before_spawning() {
    let f = Fixture::new();
    let mut session = f.prepare("type data.txt | sort", &mut || Ok(())).unwrap();
    assert!(
        matches!(session.start_terminal(80,24),Err(e) if e.kind()==io::ErrorKind::InvalidInput)
    );
    assert!(session.resume().is_err());
    session.retire().unwrap().cleanup.unwrap();
    f.clean();
}

#[test]
fn cancelling_while_copying_a_standalone_tool_retires_the_unstarted_stage() {
    let f = Fixture::new();
    let local = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let dir = local.path().join("private");
    crate::create_private(&dir).unwrap();
    let exe = dir.join("checker.exe");
    fs::write(&exe, vec![0; 256 * 1024]).unwrap();
    for (command, image) in [
        (
            Invocation::checker(exe.clone(), vec![f.project.clone()].into(), "review".into()),
            "workspace/checker.exe",
        ),
        (
            Invocation::language_server(exe.clone(), vec![]).unwrap(),
            "workspace/language-server.exe",
        ),
    ] {
        let mut copying = false;
        let workspace = crate::identity(&crate::relative::open_root(&f.project).unwrap()).unwrap();
        let res = Session::prepare(
            &f.parent,
            &f.project,
            workspace,
            Path::new(""),
            command,
            None,
            &mut || {
                for entry in fs::read_dir(&f.parent)? {
                    if entry?.path().join(image).try_exists()? {
                        copying = true;
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                }
                Ok(())
            },
        );
        assert!(copying);
        assert!(matches!(res, Err(e) if e.kind()==io::ErrorKind::Interrupted));
        f.clean();
    }
    local.close().unwrap();
}

mod edits;
mod formatter;
mod verifier;

#[test]
fn the_build_output_retry_keeps_its_directory_and_obeys_cancellation() {
    let f = Fixture::new();
    let target = f.project.join("target");
    fs::create_dir(&target).unwrap();
    let outside = f._dir.path().join("unrelated");
    fs::write(&outside, b"private").unwrap();
    fs::hard_link(&outside, target.join("artifact")).unwrap();
    let mut copied = false;
    let mut between = false;
    let result = f.prepare("git diff", &mut || {
        if fs::read_dir(&f.parent)?.next().is_some() {
            copied = true;
        } else if copied {
            // The failed stage has been retired. Its target pin must still
            // deny replacement even before the next stage is created.
            assert!(fs::rename(&target, f.project.join("replacement")).is_err());
            between = true;
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    });
    assert!(between && matches!(result, Err(e) if e.kind() == io::ErrorKind::Interrupted));
    fs::rename(target, f.project.join("replacement")).unwrap();
    f.clean();
}
