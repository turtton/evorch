//! Compare reviewed formatting and the limits of the same pinned
//! toolchain in an isolated Windows process.
use super::*;
use sha2::{Digest, Sha256};
use std::{fs, io, path::Path, process::Command, time::Instant};
use windows_security::{identity, installation::Directory, relative};

fn pinned_files(directory: &Directory) -> Vec<fs::File> {
    let folder = directory.dos_path().unwrap();
    let rows = include_str!("../../../windows-security/formatter-tools.txt");
    let names = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 2);
    assert_eq!(rows.lines().count(), 2);
    rows.lines()
        .map(|row| {
            let mut fields = row.split_whitespace();
            let name = fields.next().unwrap();
            let size: u64 = fields.next().unwrap().parse().unwrap();
            let digest = fields.next().unwrap();
            assert!(fields.next().is_none());
            assert!(names.iter().any(|entry| entry == name));
            let path = folder.join(name);
            let mut file = relative::open_source(directory.handle(), Path::new(name)).unwrap();
            assert_eq!(
                identity(&file).unwrap(),
                identity(&fs::File::open(&path).unwrap()).unwrap()
            );
            if name == "rustfmt.exe" {
                windows_security::validate_executable(&path).unwrap();
            } else {
                windows_security::validate_library(&path).unwrap();
            }
            assert_eq!(file.metadata().unwrap().len(), size);
            let mut hash = Sha256::new();
            assert_eq!(io::copy(&mut file, &mut hash).unwrap(), size);
            assert_eq!(format!("{:x}", hash.finalize()), digest);
            file
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires the pinned MSVC toolchain in a private EVORCH_TEST_RUSTFMT directory"]
async fn reviewed_host_checks_formatting_with_the_pinned_toolchain() {
    let folder = std::env::var_os("EVORCH_TEST_RUSTFMT").unwrap();
    let directory = Directory::pin(Path::new(&folder)).unwrap();
    let files = pinned_files(&directory);
    let formatter = directory.dos_path().unwrap().join("rustfmt.exe");

    let root = tempfile::tempdir().unwrap();
    tools::set_shell_job_handle_dir(root.path().join("handles")).unwrap();
    let project = root.path().join("書式 with spaces");
    fs::create_dir(&project).unwrap();
    let source = project.join("checked.rs");
    let config = project.join("rustfmt.toml");
    fs::write(&config, b"").unwrap();
    let formatted = "pub fn check() {}\n";
    fs::write(&source, formatted).unwrap();

    let ledger = SpawnLedger::new();
    let boundary = sandbox::SandboxBoundary::new(project.clone()).scratch_only_writes();
    let policy = platform::detect_owned(SandboxConfig::from_boundary(boundary), &ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project);
    let review = Arc::new(Review::default());
    shell.set_shell_escalation(review.clone(), composition::unsandboxed());
    let command = format!(
        "& '{}' --check --color never --edition 2024 --config-path .\\rustfmt.toml .\\checked.rs\nexit $LASTEXITCODE",
        formatter.to_str().unwrap().replace('\'', "''")
    );
    let script = format!(
        "# Windows PowerShell -NoProfile -NonInteractive\n[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\n{command}"
    );
    let mut call = json!({
        "command": command,
        "sandbox_access": "unsandboxed",
        "justification": "refuse this",
        "timeout_ms": 30000
    });
    let denied = shell.execute(call.clone()).await.unwrap();
    assert!(denied.is_error && denied.content.contains("fixture refused"));
    assert_eq!(ledger.child_stats().registered, 0);
    assert_eq!(fs::read_to_string(&source).unwrap(), formatted);

    call["justification"] = json!("test an approved invocation");
    for (data, expected) in [(formatted, 0), ("pub fn check(){ }\n", 1)] {
        fs::write(&source, data).unwrap();
        let result = shell.execute(call.clone()).await.unwrap();
        assert_eq!(result.is_error, expected != 0, "{}", result.content);
        let (status, output) = result.content.split_once('\n').unwrap();
        assert_eq!(
            status,
            format!("exit_code: {expected}"),
            "{}",
            result.content
        );
        if expected == 0 {
            assert!(output.trim().is_empty(), "{output:?}");
        } else {
            assert!(
                output.lines().any(|line| line == "-pub fn check(){ }"),
                "{output:?}"
            );
            assert!(
                output.lines().any(|line| line == "+pub fn check() {}"),
                "{output:?}"
            );
        }
        assert_eq!(fs::read_to_string(&source).unwrap(), data);
        assert_eq!(fs::read(&config).unwrap(), b"");
    }
    assert_eq!(ledger.child_stats().registered, 2);

    // A regular isolated command must not be upgraded to a host request.
    let isolated = shell
        .execute(json!({
            "command": "rustfmt --check checked.rs",
            "timeout_ms": 30000
        }))
        .await;
    assert!(isolated.is_err() || isolated.unwrap().is_error);
    shell.drain_shell_jobs("").await.unwrap();
    assert_eq!(
        *review.0.lock().unwrap(),
        [script.clone(), script.clone(), script]
    );
    let stats = ledger.child_stats();
    assert_eq!(stats.registered, stats.reaped);
    assert_eq!(stats.unconfirmed, 0);
    drop((files, directory));
}

#[tokio::test]
#[ignore = "requires the pinned MSVC toolchain in a private EVORCH_TEST_RUSTFMT directory"]
async fn isolated_rustfmt_loads_but_cannot_resolve_stdin_configuration() {
    // Keep the private installation and process-wide job directory separate
    // from the reviewed host test, even when libtest runs both concurrently.
    const RUN: &str = "formatter::isolated_rustfmt_loads_but_cannot_resolve_stdin_configuration";
    let current = std::env::current_exe().unwrap();
    if current.file_name().unwrap() != "formatter-harness.exe" {
        let install = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
        let target = install.path().join("formatter-harness.exe");
        fs::copy(&current, &target).unwrap();
        let output = Command::new(target)
            .args(["--ignored", "--exact", RUN, "--nocapture"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{stderr}"
        );
        eprint!("{stderr}");
        return;
    }

    let folder = std::env::var_os("EVORCH_TEST_RUSTFMT").unwrap();
    let directory = Directory::pin(Path::new(&folder)).unwrap();
    let folder = directory.dos_path().unwrap();
    let parent = current.with_file_name("shell-tools");
    fs::create_dir(&parent).unwrap();
    let tools = parent.join("rustfmt");
    windows_security::create_private(&tools).unwrap();
    // The normal portable installer in the shell checks both hashes before
    // launching. Never build the expected digests from the files under test.
    let files = include_str!("../../../windows-security/formatter-tools.txt")
        .lines()
        .map(|row| {
            let mut fields = row.split_whitespace();
            let name = fields.next().unwrap();
            let size: u64 = fields.next().unwrap().parse().unwrap();
            let digest = fields.next().unwrap();
            assert!(fields.next().is_none());
            assert_eq!(fs::copy(folder.join(name), tools.join(name)).unwrap(), size);
            json!({"name":name,"sha256":digest})
        })
        .collect::<Vec<_>>();
    assert_eq!(files.len(), 2);
    let manifest = json!({"version":1,"program":"rustfmt.exe","files":files});
    fs::write(tools.join("tool.json"), manifest.to_string()).unwrap();

    let root = tempfile::tempdir().unwrap();
    tools::set_shell_job_handle_dir(root.path().join("handles")).unwrap();
    let project = root.path().join("書式 with spaces");
    fs::create_dir(&project).unwrap();
    let source = project.join("checked.rs");
    let input = b"pub fn check(){ }\n";
    fs::write(&source, input).unwrap();
    let ledger = SpawnLedger::new();
    let policy = platform::detect_owned(SandboxConfig::new(project.clone()), &ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project.clone());
    // Rust 1.99.0's format_string loads configuration from "." even
    // with stdin. The lookup calls fs::canonicalize before reading a
    // config. An explicit --config-path also requires canonicalization.
    // Keep a successful launch control separate from that refusal.
    for (count, command, expected) in [
        (
            1,
            r#"argv ["@rustfmt","--version"]"#,
            "exit_code: 0\nrustfmt 1.10.0-stable (b940084d7e 2026-09-28)\n",
        ),
        (
            2,
            r#"type checked.rs | argv ["@rustfmt","--edition","2024","--emit","stdout"]"#,
            "exit_code: 1\nAccess is denied. (os error 5)\n",
        ),
    ] {
        let start = Instant::now();
        let result = shell
            .execute(json!({"command":command,"timeout_ms":30000}))
            .await;
        shell.drain_shell_jobs("").await.unwrap();
        eprintln!("Isolated rustfmt {command} took {:?}", start.elapsed());
        let result = result.unwrap();
        assert_eq!(result.content.replace("\r\n", "\n"), expected);
        assert_eq!(result.is_error, count == 2);
        assert_eq!(fs::read(&source).unwrap(), input);
        assert_eq!(fs::read_dir(&project).unwrap().count(), 1);
        let stats = ledger.child_stats();
        assert_eq!(
            (stats.registered, stats.reaped, stats.unconfirmed),
            (count, count, 0)
        );
    }
}
