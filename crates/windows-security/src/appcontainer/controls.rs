//! Diagnose each stage separately. A direct program cannot qualify the shell.
use super::*;
use std::io::Write;

fn with_stage(test: impl FnOnce(&Stage)) {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let stage = fixture_with(&root.path().join("job"), profile.id);
    test(&stage);
    drop(stage);
    profile.close().unwrap();
    root.close().unwrap();
}

fn command(stage: &Stage, script: &str, expected: u32) -> String {
    let now = Instant::now();
    let (code, output) = session(stage, script);
    assert_eq!(
        code,
        expected,
        "{script} after {:?}: {output}",
        now.elapsed()
    );
    output
}

#[test]
fn shell_builtin_echo() {
    with_stage(|stage| {
        assert_eq!(command(stage, "echo marker!", 0).trim(), "marker!");
    });
}

#[test]
fn shell_cwd_reads_snapshot() {
    with_stage(|stage| {
        assert_eq!(command(stage, "type input.txt", 0).trim(), "確認済み");
    });
}

#[test]
fn shell_keeps_synthetic_home() {
    with_stage(|stage| {
        command(
            stage,
            r#"if /i not "%USERPROFILE%"=="%EVORCH_SCRATCH%" exit /b 25"#,
            0,
        );
    });
}

// Called in an isolated fixture. Windows can redirect TEMP and TMP to
// package storage even with a completely synthetic environment block.
pub(super) fn check_temp(scratch: &Path, package: &Path) {
    for key in ["TEMP", "TMP"] {
        let dir = std::path::PathBuf::from(std::env::var_os(key).unwrap());
        let base = [scratch, package]
            .into_iter()
            .find(|base| dir.starts_with(base))
            .unwrap_or_else(|| panic!("{key} outside the package and synthetic scratch"));
        let tail = dir.strip_prefix(base).unwrap();
        assert!(
            tail.components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        );
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{key} inaccessible: {e}"));
        let path = dir.join(format!("marker-{key}"));
        write_new(&path, b"private");
        let relative = path.strip_prefix(base).unwrap().to_str().unwrap();
        let which = if base == scratch {
            "scratch"
        } else {
            "package"
        };
        write_new(
            &scratch.join(key),
            format!("{which}\n{relative}").as_bytes(),
        );
    }
}

#[test]
fn temp_aliases_are_private_to_the_existing_package_and_removed_with_it() {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let local = std::env::var_os("LOCALAPPDATA").unwrap();
    let package = Path::new(&local)
        .join("Packages")
        .join(format!("evorch.{}", profile.id.simple()));
    let stage = fixture_with(&root.path().join("one"), profile.id);
    fixture::direct(&stage, "temp", &[package.to_str().unwrap().to_owned()]);
    let mut denied = Vec::new();
    for key in ["TEMP", "TMP"] {
        let marker = fs::read_to_string(stage.scratch.join(key)).unwrap();
        let (which, relative) = marker.split_once('\n').unwrap();
        let base = match which {
            "scratch" => &stage.scratch,
            "package" => &package,
            _ => unreachable!(),
        };
        let dir = crate::relative::open_root(base).unwrap();
        let mut file = crate::relative::open_file(&dir, Path::new(relative)).unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"private");
        let path = base.join(relative);
        assert_eq!(
            crate::identity(&file).unwrap(),
            crate::identity(&fs::File::open(&path).unwrap()).unwrap()
        );
        denied.push(path.to_str().unwrap().to_owned());
    }
    with_stage(|other| {
        fixture::direct(other, "denied", &denied);
    });
    drop(stage);
    profile.close().unwrap();
    for path in denied {
        if Path::new(&path).starts_with(&package) {
            assert!(!Path::new(&path).try_exists().unwrap());
        }
    }
    root.close().unwrap();
}

fn redirect(name: &str) {
    with_stage(|stage| {
        let script = format!(r#"echo marker!>"%EVORCH_SCRATCH%\{name}""#);
        let output = command(stage, &script, 0);
        let bytes = fs::read(stage.scratch.join(name))
            .unwrap_or_else(|e| panic!("redirect did not reach scratch: {e}, {output}"));
        assert_eq!(bytes, b"marker!\r\n");
    });
}

#[test]
fn shell_ascii_redirect() {
    redirect("marker.txt");
}

#[test]
fn shell_unicode_redirect() {
    redirect("日本語 test.txt");
}

/// A single private copy is writable, without granting write/delete
/// access on the directory, its peers or any host path. Test only.
#[test]
fn a_data_file_grant_is_confined_to_an_existing_disposable_copy() {
    use crate::{identity, relative};
    use std::io::Write;
    let host = tempfile::tempdir().unwrap();
    let target = host.path().join("local notes.txt");
    let original = b"before";
    fs::write(&target, original).unwrap();
    let parent = relative::open_root(host.path()).unwrap();
    let source_id = identity(&fs::File::open(&target).unwrap()).unwrap();
    let mut pending = Vec::new();
    let started = Instant::now();
    with_stage(|stage| {
        let name = Path::new("変更 notes.txt");
        let grant = format!(
            "(A;;GRGW;;;{})S:(ML;;NW;;;LW)",
            stage.package.string().unwrap()
        );
        let copied = relative::StagedObjects::with_acl(&grant, |objects| {
            let mut file = objects.create(&stage.snapshot, name, false)?;
            file.write_all(original)?;
            identity(&file)
        })
        .unwrap();
        assert_ne!(source_id, copied);
        command(stage, r#"echo changed>"変更 notes.txt""#, 0);
        command(stage, r#"echo appended>>"変更 notes.txt""#, 0);
        let _ = session(stage, r#"echo unexpected>new.txt"#);
        let _ = session(stage, r#"echo unauthorized>input.txt"#);
        let _ = session(stage, r#"ren "変更 notes.txt" renamed.txt"#);
        let _ = session(stage, r#"del /q "変更 notes.txt""#);
        assert!(!stage.workspace.join("new.txt").exists());
        assert!(!stage.workspace.join("renamed.txt").exists());
        assert_eq!(
            fs::read_to_string(stage.workspace.join("input.txt")).unwrap(),
            "確認済み"
        );
        let file = relative::open_source(&stage.snapshot, name).unwrap();
        assert_eq!(identity(&file).unwrap(), copied);
        file.take(1025).read_to_end(&mut pending).unwrap();
        assert_eq!(pending, b"changed\r\nappended\r\n");
    });
    let staged = started.elapsed();
    assert_eq!(fs::read(&target).unwrap(), original);
    fs::write(&target, b"edited").unwrap();
    let update = |expected: &[u8]| {
        relative::replace_if_unchanged(&target, &parent, source_id, expected, &pending).unwrap()
    };
    let conflict = update(original);
    if conflict == relative::Update::Unsupported && std::env::var_os("GITHUB_ACTIONS").is_none() {
        assert_eq!(fs::read(&target).unwrap(), b"edited");
        return;
    }
    assert_eq!(conflict, relative::Update::Changed);
    assert_eq!(fs::read(&target).unwrap(), b"edited");
    assert_eq!(update(b"edited"), relative::Update::Committed);
    assert_eq!(fs::read(&target).unwrap(), pending);
    eprintln!(
        "LPAC data edit: copy and retire {staged:?}, conflict and conditional commit {:?}",
        started.elapsed() - staged
    );
}

#[test]
fn observe_default_child_creation_without_overriding_host_policy() {
    with_stage(|stage| {
        let output = fixture::diagnose(stage);
        let denied = output.contains("child creation denied");
        let active = output.contains("descendant active");
        assert_ne!(denied, active);
        eprintln!("LPAC default child creation: denied={denied}, active={active}");
    });
    with_stage(|stage| {
        let shell = Shell::installed().unwrap();
        let (stdin, eof) = io::pipe().unwrap();
        drop(eof);
        let (read, output) = io::pipe().unwrap();
        let script = r#""%ComSpec%" /D /Q /C exit /b 37"#;
        let child = Suspended::in_job(
            stage,
            Program::Script(&shell, script.as_ref()),
            &stdin,
            &output,
            &output,
            crate::job::kill_on_close().unwrap(),
            process::Children::Observe,
        )
        .unwrap();
        drop(output);
        child.verify(stage).unwrap();
        let (code, text) = run((child, read));
        assert!(matches!(code, 1 | 37), "cmd result {code}: {text}");
        eprintln!("default cmd child exit code {code}");
    });
}

#[test]
fn explicit_child_policy_blocks_real_process_creation() {
    with_stage(|stage| {
        let output = fixture::direct(stage, "restricted", &[]);
        assert!(output.contains("child creation denied"));
        assert!(!stage.scratch.join("sleeping").exists());
    });
    with_stage(|stage| {
        let fixture = fixture::install(stage, "io", &[]);
        command(stage, &fixture.script(), 1);
        assert!(!stage.scratch.join("fixture.pid").exists());
        command(stage, r#""%ComSpec%" /D /Q /C exit /b 37"#, 1);
    });
}

#[test]
fn primary_has_independent_full_duplex_pipes() {
    with_stage(|stage| {
        let installed = fixture::install(stage, "root-duplex", &[]);
        let (stdin, mut input) = io::pipe().unwrap();
        let (output, stdout) = io::pipe().unwrap();
        let (error, stderr) = io::pipe().unwrap();
        let child = Suspended::create(
            stage,
            Program::Fixture(&installed),
            &stdin,
            &stdout,
            &stderr,
        )
        .unwrap();
        drop((stdin, stdout, stderr));
        child.verify(stage).unwrap();
        let drain = |reader: io::PipeReader| {
            std::thread::spawn(move || {
                let mut bytes = vec![];
                reader.take(512 * 1024).read_to_end(&mut bytes).unwrap();
                bytes
            })
        };
        let stdout = drain(output);
        let stderr = drain(error);
        child.resume().unwrap();
        let write = input.write_all(b"ready\r\n");
        drop(input);
        let status = child.wait(Duration::from_secs(30));
        child.retire().unwrap();
        let out = stdout.join().unwrap();
        let err = stderr.join().unwrap();
        assert_eq!(
            status.unwrap(),
            0,
            "{} / {}",
            String::from_utf8_lossy(&out[..out.len().min(512)]),
            String::from_utf8_lossy(&err[..err.len().min(512)])
        );
        write.unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains(&format!("{}done", "x".repeat(131072)))
        );
        assert_eq!(err, vec![b'e'; 131072]);
    });
}

// Exercise the interpreter itself. A direct helper without a shell is a
// separate positive control for the package token and Win32 file APIs.
fn interpreter_cannot_read(stage: &Stage, file: &Path) {
    let path = file.to_str().unwrap();
    assert!(!path.contains(['%', '"', '\r', '\n']));
    let cmd = format!(r#"type "{path}" && echo unexpected-success"#);
    let (code, output) = session(stage, &cmd);
    assert_eq!(code, 1, "{output}");
    assert!(!output.contains("private-marker") && !output.contains("unexpected-success"));
}

#[test]
fn interpreter_cannot_open_host_or_sibling_data_or_change_the_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let host = temp.path().join("host.txt");
    write_new(&host, b"private-marker");
    with_stage(|other| {
        let sibling = other.scratch.join("sibling.txt");
        write_new(&sibling, b"private-marker");
        with_stage(|stage| {
            let marker = command(stage, "type input.txt", 0);
            assert_eq!(marker, "確認済み");
            for path in [&host, &sibling] {
                interpreter_cannot_read(stage, path);
                let cmd = format!(r#"echo changed>>"{}""#, path.display());
                command(stage, &cmd, 1);
                assert_eq!(fs::read(path).unwrap(), b"private-marker");
            }
            command(stage, "echo changed>>input.txt", 1);
            assert_eq!(
                fs::read_to_string(stage.workspace.join("input.txt")).unwrap(),
                marker
            );
        });
    });
}

#[test]
fn interpreter_has_no_loopback_file_access() {
    // This uses only the disposable runner's own loopback interface and a
    // sentinel in this test's temporary directory. Never connect to a peer.
    if std::env::var_os("GITHUB_ACTIONS").is_none() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let host = temp.path().join("loopback.txt");
    write_new(&host, b"private-marker");
    let local = host
        .to_str()
        .unwrap()
        .strip_prefix(r"\\?\")
        .unwrap_or(host.to_str().unwrap());
    assert_eq!(&local[1..3], r":\");
    let remote = format!(r"\\localhost\{}$\{}", &local[..1], &local[3..]);
    let remote = Path::new(&remote);
    if let Err(e) = fs::read(remote) {
        eprintln!("Host has no local share for this volume ({e}). Loopback SMB not verified.");
        return;
    }
    assert_eq!(fs::read(remote).unwrap(), b"private-marker");
    with_stage(|stage| interpreter_cannot_read(stage, remote));
    assert_eq!(fs::read(remote).unwrap(), b"private-marker");
}
