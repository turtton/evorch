use super::*;

fn start(f: &Fixture, script: &str) -> Session {
    let mut command = Invocation::parse(script.to_owned()).unwrap();
    command.allow_project_edits();
    let root = crate::relative::open_root(&f.project).unwrap();
    Session::prepare(
        &f.parent,
        &f.project,
        crate::identity(&root).unwrap(),
        Path::new("日本語"),
        command,
        None,
        &mut || Ok(()),
    )
    .unwrap()
}

fn finish(
    mut session: Session,
    success: bool,
) -> io::Result<Option<crate::appcontainer::PendingEdit>> {
    let Pipes {
        input,
        mut output,
        mut error,
        group,
    } = session.start()?;
    drop(input);
    session.resume()?;
    // All commands here have fixed, small outputs.
    let code = session.wait(Duration::from_secs(10))?;
    let mut bytes = Vec::new();
    output.read_to_end(&mut bytes)?;
    error.read_to_end(&mut bytes)?;
    assert_eq!(
        code == 0,
        success,
        "{code}: {}",
        String::from_utf8_lossy(&bytes)
    );
    let retired = session.retire_with_edits()?;
    assert!(group.leader().is_none());
    retired.process.cleanup?;
    retired.edit
}

fn changed(f: &Fixture) -> crate::appcontainer::PendingEdit {
    let edit = finish(start(f, "echo changed>data.txt"), true)
        .unwrap()
        .unwrap();
    f.clean();
    assert_eq!(edit.relative_path(), Path::new("日本語/data.txt"));
    edit
}

#[test]
fn collect_only_after_success_and_commit_only_after_authorization() {
    let f = Fixture::new();
    assert!(finish(start(&f, "type data.txt"), true).unwrap().is_none());
    assert!(
        finish(start(&f, "echo fail>data.txt&exit /b 7"), false)
            .unwrap()
            .is_none()
    );
    f.clean();
    let cancelled = changed(&f)
        .commit(|| Err(io::ErrorKind::Interrupted.into()))
        .unwrap_err();
    if cancelled.kind() == io::ErrorKind::Unsupported
        && std::env::var_os("GITHUB_ACTIONS").is_none()
    {
        return;
    }
    assert_eq!(cancelled.kind(), io::ErrorKind::Interrupted, "{cancelled}");
    f.clean();
    let start = std::time::Instant::now();
    changed(&f).commit(|| Ok(())).unwrap();
    assert_eq!(
        fs::read(f.project.join("日本語/data.txt")).unwrap(),
        b"changed\r\n"
    );
    eprintln!("LPAC isolated edit and TxF commit: {:?}", start.elapsed());
}

#[test]
fn recheck_original_identity_contents_and_streams_before_committing() {
    for change in ["content", "file", "parent", "stream"] {
        let f = Fixture::new();
        let path = f.project.join("日本語/data.txt");
        let edit = changed(&f);
        match change {
            "content" => fs::write(&path, "new data").unwrap(),
            "file" => {
                fs::rename(&path, f.project.join("old")).unwrap();
                fs::write(&path, b"original").unwrap();
            }
            "parent" => {
                let old = f.project.join("old");
                let dir = path.parent().unwrap();
                fs::rename(dir, &old).unwrap();
                fs::create_dir(dir).unwrap();
                fs::rename(old.join("data.txt"), &path).unwrap();
            }
            "stream" => fs::write(path.with_file_name("data.txt:other"), b"added").unwrap(),
            _ => unreachable!(),
        }
        let expected = fs::read(&path).unwrap();
        assert!(
            edit.commit(|| panic!("gate reached after {change} change"))
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), expected);
    }
}

#[test]
fn multiple_changes_oversized_copies_and_cleanup_errors_never_publish() {
    let f = Fixture::new();
    let dir = f.project.join("日本語");
    fs::write(dir.join("other.md"), "untouched").unwrap();
    assert!(finish(start(&f, "echo x>data.txt&&echo y>other.md"), true).is_err());
    f.clean();
    assert_eq!(fs::read(dir.join("other.md")).unwrap(), b"untouched");
    for problem in ["size", "stream", "cleanup"] {
        let f = Fixture::new();
        let mut session = start(&f, "echo update>data.txt");
        let pipes = session.start().unwrap();
        session.resume().unwrap();
        assert_eq!(session.wait(Duration::from_secs(10)).unwrap(), 0);
        let stage = &session.resources.as_ref().unwrap().project.stage;
        let mut pin = None;
        match problem {
            "size" => fs::OpenOptions::new()
                .write(true)
                .open(stage.cwd.join("data.txt"))
                .unwrap()
                .set_len((4 << 20) + 1)
                .unwrap(),
            "stream" => fs::write(stage.cwd.join("data.txt:extra"), b"added").unwrap(),
            "cleanup" => pin = Some(stage.snapshot.try_clone().unwrap()),
            _ => unreachable!(),
        }
        let retired = session.retire_with_edits().unwrap();
        assert!(pipes.group.leader().is_none());
        if problem == "cleanup" {
            assert!(retired.process.cleanup.is_err());
            assert!(retired.edit.unwrap().is_none());
        } else {
            retired.process.cleanup.unwrap();
            assert!(retired.edit.is_err(), "{problem}");
        }
        assert_eq!(
            fs::read(f.project.join("日本語/data.txt")).unwrap(),
            b"original"
        );
        drop(pin);
    }
}

#[test]
fn grants_never_cover_hidden_directories_rules_or_programs() {
    let f = Fixture::new();
    let dir = f.project.join("日本語");
    fs::create_dir(dir.join(".git")).unwrap();
    for name in [
        r".git\config.txt",
        "AGENTS.md",
        "task.exe",
        "helper.dll",
        "launch.cmd",
    ] {
        fs::write(dir.join(name), b"untouched").unwrap();
        let cmd = format!("echo changed>{name}");
        assert!(finish(start(&f, &cmd), false).unwrap().is_none());
        assert_eq!(fs::read(dir.join(name)).unwrap(), b"untouched");
    }
    f.clean();
}

#[test]
fn hidden_or_system_ancestors_deny_edits_at_import_and_at_commit() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
    };
    let set = |dir: &Path, attribute| {
        let name = dir.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        // SAFETY: a terminated path to a fresh disposable fixture.
        let result = unsafe { SetFileAttributesW(name.as_ptr(), attribute) };
        assert_ne!(result, 0, "{}", io::Error::last_os_error());
    };
    for attribute in [FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM] {
        let f = Fixture::new();
        let dir = f.project.join("日本語");
        set(&dir, attribute);
        assert!(
            finish(start(&f, "echo refused>data.txt"), false)
                .unwrap()
                .is_none()
        );
        f.clean();
        set(&dir, FILE_ATTRIBUTE_NORMAL);
        let pending = changed(&f);
        set(&dir, attribute);
        assert!(
            pending
                .commit(|| panic!("a protected parent cannot reach commit"))
                .is_err()
        );
        set(&dir, FILE_ATTRIBUTE_NORMAL);
        f.clean();
    }
}
