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
    assert!(edit.relative_paths().eq([Path::new("日本語/data.txt")]));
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
fn source_edits_commit_atomically_and_keep_the_eighth_file_checked() {
    for outcome in ["cancel", "conflict", "overflow", "commit"] {
        let f = Fixture::new();
        let dir = f.project.join("日本語");
        fs::create_dir(dir.join("src")).unwrap();
        let names = [
            r"src\main.rs",
            r"src\code.c",
            r"src\code.h",
            r"src\more.cpp",
            "more.hpp",
            "main.go",
            "readme.MD",
            "data.txt",
            "ninth.tsv",
        ];
        for name in names {
            fs::write(dir.join(name), "original").unwrap();
        }
        let count = if outcome == "overflow" { 9 } else { 8 };
        let script = names[..count]
            .iter()
            .map(|name| format!("echo clean>{name}"))
            .collect::<Vec<_>>()
            .join("&&");
        let since = std::time::Instant::now();
        let pending = finish(start(&f, &script), true);
        f.clean();
        let mut raced = None;
        let mut gates = 0;
        if outcome == "overflow" {
            assert!(matches!(pending, Err(e) if e.kind() == io::ErrorKind::Unsupported));
        } else {
            let edit = pending.unwrap().unwrap();
            assert_eq!(edit.relative_paths().len(), count);
            if outcome == "conflict" {
                let last = f.project.join(edit.relative_paths().last().unwrap());
                fs::write(&last, "host").unwrap();
                raced = Some(last);
            }
            let result = edit.commit(|| {
                gates += 1;
                assert!(raced.is_none());
                // Every replacement has been staged and all file handles
                // closed. Host readers still see only the original set.
                for name in &names[..count] {
                    assert_eq!(fs::read(dir.join(name))?, b"original");
                    assert!(
                        fs::OpenOptions::new()
                            .write(true)
                            .open(dir.join(name))
                            .is_err()
                    );
                }
                if outcome == "cancel" {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            });
            if matches!(&result, Err(e) if e.kind() == io::ErrorKind::Unsupported)
                && std::env::var_os("GITHUB_ACTIONS").is_none()
            {
                return;
            }
            match outcome {
                "commit" => result.unwrap(),
                "cancel" => assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted),
                _ => assert!(result.is_err()),
            }
        }
        assert_eq!(gates, usize::from(matches!(outcome, "commit" | "cancel")));
        eprintln!(
            "Isolated batch of {count} ({outcome}): {:?}",
            since.elapsed()
        );
        for (index, name) in names.iter().enumerate() {
            let path = dir.join(name);
            let expected = if Some(&path) == raced.as_ref() {
                "host"
            } else if outcome == "commit" && index < count {
                "clean\r\n"
            } else {
                "original"
            };
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                expected,
                "{outcome}: {name}"
            );
        }
    }
}

#[test]
fn oversized_copies_and_cleanup_errors_never_publish() {
    for problem in ["size", "stream", "cleanup"] {
        let f = Fixture::new();
        let source = f.project.join("日本語/example.rs");
        fs::write(&source, "old").unwrap();
        let mut session = start(&f, "echo update>data.txt&&echo new>example.rs");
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
        assert_eq!(fs::read(source).unwrap(), b"old");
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
        "Build.RS",
        "cmakeLISTS.txt",
        "requirements.txt",
        "Cargo.toml",
        "go.mod",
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

#[test]
fn new_literal_output_requires_the_captured_parent_and_an_absent_name() {
    for action in ["collision", "replaced-parent", "cancel", "commit"] {
        let f = Fixture::new();
        let parent = f.project.join("日本語");
        let path = parent.join("新規 file.rs");
        let before = std::time::Instant::now();
        let pending = finish(start(&f, r#"echo // content>>"新規 file.rs""#), true)
            .unwrap()
            .unwrap();
        f.clean();
        assert!(
            pending
                .relative_paths()
                .eq([Path::new("日本語/新規 file.rs")])
        );
        assert!(!path.try_exists().unwrap());
        match action {
            "collision" => fs::write(parent.join("新規 FILE.RS"), b"concurrent").unwrap(),
            "replaced-parent" => {
                fs::rename(&parent, f.project.join("old")).unwrap();
                fs::create_dir(&parent).unwrap();
            }
            _ => {}
        }
        let result = pending.commit(|| match action {
            "commit" => Ok(()),
            "cancel" => Err(io::ErrorKind::Interrupted.into()),
            _ => panic!("unsafe creation reached gate: {action}"),
        });
        if action == "commit" {
            result.unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"// content\r\n");
            eprintln!(
                "LPAC isolated create and TxF commit: {:?}",
                before.elapsed()
            );
        } else {
            let error = result.unwrap_err();
            if action == "cancel" {
                assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            }
            if action == "collision" {
                assert_eq!(fs::read(&path).unwrap(), b"concurrent");
            } else {
                assert!(!path.try_exists().unwrap());
            }
        }
    }
}

#[test]
fn literal_output_cannot_create_rules_or_hidden_files_or_grant_directory_writes() {
    let f = Fixture::new();
    let dir = f.project.join("日本語");
    for name in [
        "build.rs",
        "AGENTS.md",
        "requirements.txt",
        ".hidden.txt",
        "new.exe",
    ] {
        assert!(
            finish(start(&f, &format!("echo denied>{name}")), false)
                .unwrap()
                .is_none()
        );
        assert!(!dir.join(name).try_exists().unwrap());
    }
    for script in [
        "echo hi>new.txt&&echo extra>other.txt",
        "echo hi>data.txt&&echo extra>new.txt",
    ] {
        assert!(finish(start(&f, script), false).unwrap().is_none());
        assert!(!dir.join("new.txt").try_exists().unwrap());
        assert!(!dir.join("other.txt").try_exists().unwrap());
        assert_eq!(fs::read(dir.join("data.txt")).unwrap(), b"original");
    }
    f.clean();
}
