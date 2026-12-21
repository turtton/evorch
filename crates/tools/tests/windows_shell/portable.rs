//! Install a disposable copy of this test harness, separate from the
//! project, to exercise current_exe and the real sandbox owner.
use super::*;
use sha2::{Digest, Sha256};
use std::{fs, path::Path, process::Command};

// GetShortPathNameW returns the long name on volumes with 8.3 generation
// disabled. Verify identity in either case and use the actual TEMP spelling.
fn short_path(path: &Path) -> std::path::PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut buf = vec![0u16; 32768];
    // SAFETY: the input is terminated and the output buffer has the stated length.
    let size =
        unsafe { GetShortPathNameW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    assert!(
        size > 0 && size < buf.len(),
        "{}",
        std::io::Error::last_os_error()
    );
    let short = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..size]));
    assert_eq!(short.canonicalize().unwrap(), path.canonicalize().unwrap());
    short
}

#[tokio::test]
async fn portable_tools_are_pinned_until_the_job_retires() {
    const RUN: &str = "portable::portable_tools_are_pinned_until_the_job_retires";
    let current = std::env::current_exe().unwrap();
    if current.file_name().unwrap() != "portable-harness.exe" {
        let install = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
        let target = install.path().join("portable-harness.exe");
        fs::copy(&current, &target).unwrap();
        let temp = install.path().join("private long temp directory");
        windows_security::create_private(&temp).unwrap();
        let temp = short_path(&temp);
        let output = Command::new(target)
            .env("TMP", &temp)
            .env("TEMP", &temp)
            .args(["--exact", RUN, "--nocapture"])
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let test = tempfile::tempdir().unwrap();
    tools::set_shell_job_handle_dir(test.path().join("handles")).unwrap();
    let project = test.path().join("project");
    let cwd = project.join("試験");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("data.txt"), "original").unwrap();
    fs::write(cwd.join("included.dll"), "project").unwrap();
    fs::write(cwd.join("check.exe"), "project shadow").unwrap();
    let directory = current.with_file_name("shell-tools");
    fs::create_dir(&directory).unwrap();
    let folder = directory.join("fixture");
    windows_security::create_private(&folder).unwrap();
    let program = folder.join("check.exe");
    let dll = folder.join("included.dll");
    let record = folder.join("tool.json");
    fs::copy(env!("CARGO_BIN_EXE_comment-checker-test-fixture"), &program).unwrap();
    fs::write(&dll, "only the selected bytes").unwrap();
    let entry = |path: &Path| {
        json!({
            "name":path.file_name().unwrap().to_str().unwrap(),
            "sha256":format!("{:x}",Sha256::digest(fs::read(path).unwrap()))
        })
    };
    let doc = json!({"version":1,"program":"check.exe","files":[entry(&program),entry(&dll)]});
    fs::write(&record, doc.to_string()).unwrap();
    // Same names, different bytes. A shared loader directory cannot satisfy both.
    let reader = directory.join("reader");
    windows_security::create_private(&reader).unwrap();
    let other_program = reader.join("check.exe");
    let other_dll = reader.join("included.dll");
    let other_record = reader.join("tool.json");
    fs::copy(&program, &other_program).unwrap();
    fs::write(&other_dll, "the other selected bytes").unwrap();
    fs::write(
        &other_record,
        json!({
            "version":1,"program":"check.exe","files":[entry(&other_program),entry(&other_dll)]
        })
        .to_string(),
    )
    .unwrap();

    let ledger = SpawnLedger::new();
    let scratch = test.path().join("long scratch directory");
    windows_security::create_private(&scratch).unwrap();
    let boundary =
        sandbox::SandboxBoundary::new(project.clone()).with_scratch(short_path(&scratch));
    let policy = platform::detect_owned(SandboxConfig::from_boundary(boundary), &ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project.clone());
    let args = json!([
        "@fixture",
        "--portable-fixture",
        "two words",
        "x & echo hidden",
        "|",
        "",
        "文字"
    ]);
    let request = json!({"command":format!("argv {args}"),"cwd":"試験"});
    let out = shell.execute(request.clone()).await.unwrap();
    assert!(
        !out.is_error && out.content.contains("portable-ok"),
        "{}",
        out.content
    );
    assert_eq!(fs::read(cwd.join("data.txt")).unwrap(), b"original");
    assert!(!cwd.join("created").exists());

    let refused = |result| {
        assert!(
            matches!(result, Err(tools::ToolError::SpawnFailed { .. })),
            "{result:?}"
        )
    };
    for changed in [&dll, &record, &program] {
        let original = fs::read(changed).unwrap();
        fs::write(changed, b"changed").unwrap();
        refused(shell.execute(request.clone()).await);
        fs::write(changed, original).unwrap();
    }
    let extra = folder.join("unexpected.dll");
    fs::write(&extra, "other").unwrap();
    refused(shell.execute(request.clone()).await);
    fs::remove_file(&extra).unwrap();
    fs::hard_link(&dll, test.path().join("elsewhere")).unwrap();
    refused(shell.execute(request.clone()).await);
    fs::remove_file(test.path().join("elsewhere")).unwrap();
    let mut interactive = request.clone();
    interactive["interactive"] = json!(true);
    assert!(shell.execute(interactive).await.is_err());

    let pipeline = format!("argv {args} | findstr /i portable-ok | sort");
    assert!(
        shell
            .execute(json!({"command":pipeline,"cwd":"試験","interactive":true}))
            .await
            .is_err()
    );
    assert!(matches!(
        shell
            .execute(json!({"command":format!("argv {args} | sort | cmd"),"cwd":"試験"}))
            .await,
        Err(tools::ToolError::SandboxUnavailable { .. })
    ));
    let emit = r#"argv ["@fixture","--portable-fixture","emit"]"#;
    let pass = r#"argv ["@reader","--portable-fixture","pass","||","a\"|b",""]"#;
    let accept = r#"argv ["@fixture","--portable-fixture","accept"]"#;
    let chain = json!({"command":format!("{emit} | {pass} | {accept} | sort"),"cwd":"試験"});
    for path in [&other_dll, &other_record, &other_program] {
        let original = fs::read(path).unwrap();
        fs::write(path, b"changed").unwrap();
        refused(shell.execute(chain.clone()).await);
        fs::write(path, original).unwrap();
    }
    let mut terminal = chain.clone();
    terminal["interactive"] = json!(true);
    assert!(shell.execute(terminal).await.is_err());
    for invalid in [
        format!("{emit} | sort | cmd | {pass}"),
        format!(r#"{emit} | argv ["./check.exe"]"#),
    ] {
        assert!(matches!(
            shell.execute(json!({"command":invalid,"cwd":"試験"})).await,
            Err(tools::ToolError::SandboxUnavailable { .. })
        ));
    }
    let mixed = r#"type data.txt | argv ["@reader","--portable-fixture","text"]"#;
    let interleaved = r#"argv ["@fixture","--portable-fixture","start"] | sort | argv ["@fixture","--portable-fixture","after-filter"] | argv ["@reader","--portable-fixture","last"]"#;
    let original = fs::read(&other_dll).unwrap();
    fs::write(&other_dll, b"tampered").unwrap();
    refused(
        shell
            .execute(json!({"command":interleaved,"cwd":"試験"}))
            .await,
    );
    fs::write(&other_dll, original).unwrap();
    assert!(
        shell
            .execute(json!({"command":mixed,"cwd":"試験","interactive":true}))
            .await
            .is_err()
    );
    let blocked = sandbox::SandboxBoundary::new(project.clone()).with_scratch(short_path(&folder));
    let policy = platform::detect_owned(SandboxConfig::from_boundary(blocked), &ledger).unwrap();
    let protected = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project);
    refused(protected.execute(request).await);
    assert_eq!(ledger.child_stats().registered, 1);

    // This local stand-in checks the ACL on both resources. The package
    // suite separately starts an actual interpreter with the same layout.
    let python = directory.join("library");
    windows_security::create_private(&python).unwrap();
    let exe = python.join("python.exe");
    let runtime = python.join("python314.dll");
    let zip = python.join("python314.zip");
    let pth = python.join("python314._pth");
    fs::copy(&program, &exe).unwrap();
    fs::write(&runtime, b"runtime").unwrap();
    fs::write(&zip, b"library").unwrap();
    fs::write(&pth, b"python314.zip\n").unwrap();
    let record_python = python.join("tool.json");
    let resource_doc = || {
        json!({"version":2, "program":"python.exe","files":[entry(&exe),entry(&runtime),entry(&zip),entry(&pth)]}).to_string()
    };
    fs::write(&record_python, resource_doc()).unwrap();
    let resources = || {
        shell.execute(
            json!({"command":r#"argv ["@library","--portable-fixture","resources"]"#,"cwd":"試験"}),
        )
    };
    fs::write(&pth, b"python314.zip\n.\n").unwrap();
    fs::write(&record_python, resource_doc()).unwrap();
    refused(resources().await);
    fs::write(&pth, b"python314.zip\n").unwrap();
    fs::write(&record_python, resource_doc()).unwrap();
    for resource in [&zip, &pth] {
        let original = fs::read(resource).unwrap();
        fs::remove_file(resource).unwrap();
        refused(resources().await);
        fs::write(resource, b"tampered").unwrap();
        refused(resources().await);
        fs::write(resource, original).unwrap();
        let link = test.path().join("elsewhere");
        fs::hard_link(resource, &link).unwrap();
        refused(resources().await);
        fs::remove_file(link).unwrap();
        let mut stream = resource.as_os_str().to_owned();
        stream.push(":extra");
        fs::write(&stream, b"other").unwrap();
        refused(resources().await);
        fs::remove_file(&stream).unwrap();
    }
    assert_eq!(ledger.child_stats().registered, 1);
    for command in [mixed, interleaved] {
        let output = shell
            .execute(json!({"command":command,"cwd":"試験"}))
            .await
            .unwrap();
        assert!(
            !output.is_error && output.content.contains("mixed-ok"),
            "{}",
            output.content
        );
        assert_eq!(fs::read(cwd.join("data.txt")).unwrap(), b"original");
    }
    let result = resources().await.unwrap();
    assert!(
        !result.is_error && result.content.contains("resources-read-only"),
        "{}",
        result.content
    );

    let result = shell
        .execute(json!({"command":pipeline,"cwd":"試験"}))
        .await
        .unwrap();
    assert!(
        !result.is_error && result.content.contains("portable-ok"),
        "{}",
        result.content
    );
    assert_eq!(fs::read(cwd.join("data.txt")).unwrap(), b"original");
    let roundtrip = shell.execute(chain).await.unwrap();
    assert!(
        !roundtrip.is_error && roundtrip.content.contains("bytes-intact"),
        "{}",
        roundtrip.content
    );
    let failure = shell.execute(json!({
        "command":r#"argv ["@fixture","--portable-fixture","fail"] | argv ["@reader","--portable-fixture","reject"]"#,
        "cwd":"試験",
    })).await.unwrap();
    assert!(
        failure.is_error && failure.content.contains("exit_code: 19"),
        "{}",
        failure.content
    );
    assert_eq!(fs::read(cwd.join("data.txt")).unwrap(), b"original");
    assert!(!cwd.join("created").exists());

    let job = shell
        .execute(
            json!({"command":format!(r#"argv ["@fixture","--portable-fixture","wait"] | {pass} | sort"#),
        "cwd":"試験","yield_ms":0,"timeout_ms":30000}),
        )
        .await
        .unwrap();
    let id = &job.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let ready = shell.execute(json!({"action":"poll","job_id":id,"return_on":"output","cursor":0,"max_wait_ms":15000})).await.unwrap();
    assert!(
        ready.content.contains("portable-ready"),
        "{}",
        ready.content
    );
    for path in [
        &dll,
        &record,
        &program,
        &other_dll,
        &other_record,
        &other_program,
    ] {
        assert!(fs::write(path, "replaced").is_err());
    }
    let stopped = shell
        .execute(json!({"action":"stop","job_id":id,"yield_ms":15000}))
        .await
        .unwrap();
    assert_eq!(stopped.detail.unwrap()["shell_job"]["status"], "cancelled");
    shell.drain_shell_jobs("").await.unwrap();
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (8, 8, 0)
    );
    for path in [&other_dll, &other_record, &other_program] {
        fs::remove_file(path).unwrap();
    }
    fs::remove_dir(reader).unwrap();
    fs::rename(&folder, directory.join("retired")).unwrap();
    for name in ["tool.json", "included.dll", "check.exe"] {
        fs::remove_file(directory.join("retired").join(name)).unwrap();
    }
}
