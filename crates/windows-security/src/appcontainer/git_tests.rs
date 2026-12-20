use super::*;
use std::ffi::OsString;

fn measure(stage: &mut Stage) -> io::Result<bool> {
    let start = Instant::now();
    let image = Shell::git(stage, &mut || Ok(()))?;
    // Never let the loader search a workspace for imported libraries.
    stage.cwd = image.path().parent().unwrap().to_path_buf();
    assert_eq!(stage.cwd, stage.workspace.join("git bin"));
    let elapsed = start.elapsed();
    let mut args = [
        "--no-pager",
        "diff",
        "--no-index",
        "--no-ext-diff",
        "--no-textconv",
        "--",
    ]
    .map(OsString::from)
    .to_vec();
    args.extend(["old.txt", "new.txt"].map(|name| stage.workspace.join(name).into_os_string()));
    let (input, writer) = io::pipe()?;
    drop(writer);
    let (reader, output) = io::pipe()?;
    let child = Suspended::create(
        stage,
        Program::Executable(&image, &args),
        &input,
        &output,
        &output,
    )?;
    drop((input, output));
    child.verify(stage).unwrap();
    let drain = std::thread::spawn(move || {
        let mut buf = vec![];
        reader.take(8192).read_to_end(&mut buf).unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    });
    child.resume().unwrap();
    let code = child.wait(Duration::from_secs(15));
    child.retire().unwrap();
    let patch = drain.join().unwrap();
    let code = code?;
    let ok = code == 1 && patch.contains("-previous") && patch.contains("+updated");
    eprintln!(
        "LPAC Git staged, prepare={elapsed:?}, total={:?}, code={code:#x}, patch={ok}",
        start.elapsed()
    );
    if !ok {
        let reason = patch.lines().next().unwrap_or_default();
        eprintln!("LPAC Git first diagnostic: {reason:?}");
    }
    Ok(ok)
}

#[test]
fn qualify_git_for_windows_without_an_ambient_loader_path() {
    if std::env::var_os("GITHUB_ACTIONS").is_none() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    {
        let profile = Profile::new().unwrap();
        let mut stage = fixture_with(&root.path().join(profile.id.to_string()), profile.id);
        write_new(&stage.workspace.join("old.txt"), b"previous\n");
        write_new(&stage.workspace.join("new.txt"), b"updated\n");
        write_new(
            &stage.workspace.join("zlib1.dll"),
            b"invalid workspace library",
        );
        assert!(measure(&mut stage).unwrap());
        drop(stage);
        profile.close().unwrap();
    }
    root.close().unwrap();
}

// This control goes through the real repository view, Job and cleanup.
// Use a new, known fixture before adding hostile local Git configuration.
#[test]
fn isolated_index_diff_matches_git_for_windows() {
    if std::env::var_os("GITHUB_ACTIONS").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("Japanese 日本語");
    let private = dir.path().join("stage");
    crate::create_private(&private).unwrap();
    let sub = workspace.join("sub folder");
    fs::create_dir_all(&sub).unwrap();
    let exe = crate::installation::program_files()
        .unwrap()
        .join(r"Git\cmd\git.exe");
    let (_file, _parents) = crate::installation::pin_executable(&exe).unwrap();
    let reference = |args: &[&str]| {
        let mut command = Command::new(&exe);
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                command.env_remove(key);
            }
        }
        let result = command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("empty"))
            .current_dir(&workspace)
            .args([
                "--no-pager",
                "-c",
                "core.autocrlf=true",
                "-c",
                "core.filemode=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{:?}", result.status);
        result.stdout
    };
    reference(&["init", "--template="]);
    let path = sub.join("変更.txt");
    let sibling = workspace.join("sibling");
    fs::write(&path, "first\r\nbefore\r\n").unwrap();
    fs::write(&sibling, "before\r\n").unwrap();
    reference(&["add", "."]);
    fs::write(&path, "first\r\nafter\r\n").unwrap();
    fs::write(&sibling, "elsewhere\r\n").unwrap();
    let expected = reference(&["diff", "--", "sub folder/変更.txt"]);
    assert!(String::from_utf8_lossy(&expected).contains("+after"));
    assert!(!String::from_utf8_lossy(&expected).contains("elsewhere"));
    fs::write(
        workspace.join(".git/config"),
        "[diff]\nexternal = unavailable.exe\n[core]\nfsmonitor = unavailable.exe\n",
    )
    .unwrap();
    fs::write(workspace.join("libz-1.dll"), b"invalid loader candidate").unwrap();
    let id = crate::identity(&crate::relative::open_root(&workspace).unwrap()).unwrap();
    let mut session = Session::prepare(
        &private,
        &workspace,
        id,
        Path::new("sub folder"),
        Invocation::git_diff(Some("変更.txt".into())),
        &mut || Ok(()),
    )
    .unwrap();
    let Pipes {
        input,
        mut output,
        mut error,
        ..
    } = session.start().unwrap();
    drop(input);
    session.resume().unwrap();
    let status = session.wait(Duration::from_secs(15)).unwrap();
    let mut stdout = Vec::new();
    output.read_to_end(&mut stdout).unwrap();
    let mut stderr = String::new();
    error.read_to_string(&mut stderr).unwrap();
    session.retire().unwrap().cleanup.unwrap();
    assert_eq!(status, 0, "{stderr}");
    assert_eq!(stdout, expected);
    assert_eq!(fs::read_dir(&private).unwrap().count(), 0);
}
