use super::*;
use std::ffi::OsString;

fn measure(stage: &mut Stage, staged: bool) -> io::Result<bool> {
    let start = Instant::now();
    let image = Shell::qualification_git(staged.then_some(stage))?;
    // Never let the loader search a workspace for imported libraries.
    stage.cwd = image.path().parent().unwrap().to_path_buf();
    assert!(!stage.cwd.starts_with(&stage.workspace));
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
        "LPAC Git staged={staged}, prepare={elapsed:?}, total={:?}, code={code:#x}, patch={ok}",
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
    for staged in [false, true] {
        let profile = Profile::new().unwrap();
        let mut stage = fixture_with(&root.path().join(profile.id.to_string()), profile.id);
        write_new(&stage.workspace.join("old.txt"), b"previous\n");
        write_new(&stage.workspace.join("new.txt"), b"updated\n");
        write_new(
            &stage.workspace.join("zlib1.dll"),
            b"invalid workspace library",
        );
        if let Err(error) = measure(&mut stage, staged) {
            eprintln!("LPAC Git staged={staged} unavailable: {error}");
        }
        drop(stage);
        profile.close().unwrap();
    }
    root.close().unwrap();
}
