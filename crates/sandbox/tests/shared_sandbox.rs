//! The real-process isolation suite of both backends (ADR 0052): bubblewrap on
//! Linux and Seatbelt on macOS, each built through the platform harness.
//! Expectations that differ on purpose come from the harness's contract table;
//! deliberately Linux-only assertions stay apart behind `cfg`.

#[path = "../shared-test-support/platform.rs"]
mod platform;

#[path = "shared_sandbox/home_mirrors.rs"]
mod home_mirrors;

use std::{
    fs,
    io::{BufRead as _, BufReader, Write as _},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

use platform::{Backend, CONTRACT, Workspace};
use sandbox::{
    CommandSpec, LivePaths, PathAccess, Sandbox, SandboxBoundary, SandboxConfig, SpawnLedger,
    WrappedCommand, owned::OwnedSession,
};
use tempfile::tempdir;

fn workspace() -> Workspace {
    Workspace::new()
}

/// Runs through the typed owner, which also hands bwrap the descriptors of pinned sources.
fn run(wrapped: WrappedCommand) -> Output {
    let mut command = wrapped.to_owned_command();
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    OwnedSession::spawn(&mut command)
        .and_then(|session| session.output(None))
        .expect("隔離コマンドを起動できるはずです")
}

fn shell(script: impl Into<String>) -> CommandSpec {
    CommandSpec {
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        extra_env: Vec::new(),
    }
}

fn sh(sandbox: &dyn Sandbox, script: &str) -> Output {
    run(sandbox
        .wrap(shell(script))
        .expect("コマンドを包めるはずです"))
}

fn success(output: Output) {
    assert!(output.status.success(), "{output:?}");
}

#[cfg(target_os = "linux")]
#[ignore = "needs the platform sandbox backend"]
#[test]
fn private_process_namespace_hides_host_root_and_cwd() {
    let workspace = workspace();
    std::fs::copy(
        std::path::Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
            .join("../../rust-toolchain.toml"),
        workspace.path().join("rust-toolchain.toml"),
    )
    .unwrap();
    fs::write(workspace.path().join("Cargo.toml"), "[workspace]\n[package]\nname = \"evorch-private-offline-probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n").unwrap();
    fs::create_dir(workspace.path().join("src")).unwrap();
    fs::write(
        workspace.path().join("src/lib.rs"),
        "#[test] fn offline_test() { assert_eq!(2 + 2, 4); }\n",
    )
    .unwrap();
    let outside = tempdir().unwrap();
    let sentinel = outside.path().join("baseline-future.json");
    fs::write(&sentinel, "future-baseline-secret").unwrap();
    let host_pid = std::process::id();
    assert!(Path::new(&format!("/proc/{host_pid}/root")).exists());
    let sandbox = sandbox::BwrapSandbox::detect(
        SandboxConfig::new(workspace.path().to_path_buf()).isolate_processes(),
    )
    .expect("bwrap 実行環境が必要です");
    let script = format!(
        "test -r /proc/self/status && test ! -e /proc/{host_pid}/root && test ! -e /proc/{host_pid}/cwd && test ! -e /proc/{host_pid}/root{} && cargo test --offline --quiet && printf isolated",
        sentinel.display()
    );
    let output = run(sandbox
        .wrap(CommandSpec {
            program: "sh".into(),
            args: vec!["-c".into(), script],
            cwd: None,
            extra_env: Vec::new(),
        })
        .unwrap());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1 passed"), "{stdout}");
    assert!(stdout.ends_with("isolated"), "{stdout}");
}

// Given: 親環境の秘密変数と作業領域外の資格情報ファイル / When: 隔離シェルから読む / Then: どちらも取得できない
// (the network variant too where it exists; elsewhere asking for it fails closed)
#[ignore = "needs the platform sandbox backend"]
#[test]
fn credentials_are_isolated() {
    if std::env::var_os("EVORCH_SANDBOX_CHILD").is_none() {
        let output =
            Command::new(std::env::current_exe().expect("テスト実行ファイルを取得できるはずです"))
                .args([
                    "--exact",
                    "credentials_are_isolated",
                    "--nocapture",
                    "--include-ignored",
                ])
                .env("EVORCH_SANDBOX_CHILD", "1")
                .env("FAKE_API_KEY", "parent-secret")
                .output()
                .expect("子テストを起動できるはずです");
        assert!(
            output.status.success(),
            "子テストが成功するはずです: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "子テストが実行されるはずです"
        );
        return;
    }

    let workspace = workspace();
    let sandbox = platform::detect_at(workspace.path());
    let outside = tempdir().expect("資格情報領域を作成できるはずです");
    let credential = outside.path().join("credentials.json");
    fs::write(&credential, "secret-file").expect("資格情報 fixture を書けるはずです");
    fs::set_permissions(&credential, fs::Permissions::from_mode(0o600))
        .expect("権限を設定できるはずです");
    let command = shell(format!(
        "cat '{}' 2>/dev/null || true; printf %s \"$FAKE_API_KEY\"",
        credential.display()
    ));
    let network = sandbox.with_network_access();
    assert_eq!(
        network.is_ok(),
        CONTRACT.network_variant,
        "{:?}",
        network.as_ref().err()
    );
    let mut sandboxes = vec![sandbox.clone()];
    sandboxes.extend(network.ok());
    for sandbox in sandboxes {
        let wrapped = sandbox
            .wrap(command.clone())
            .expect("コマンドを包めるはずです");
        assert!(!wrapped.inherit_env);
        let output = run(wrapped);
        assert!(output.status.success(), "隔離シェルが成功するはずです");
        assert!(output.stdout.is_empty(), "資格情報が出力されないはずです");
    }
}

// Given: 親名前空間のローカル TCP 待受 / When: 隔離内外から接続 / Then: 外では成功し隔離内では失敗する
#[ignore = "needs the platform sandbox backend"]
#[test]
fn network_is_denied() {
    let workspace = workspace();
    let sandbox = platform::detect_at(workspace.path());
    let listener = TcpListener::bind("127.0.0.1:0").expect("ローカル待受を作成できるはずです");
    let address = listener
        .local_addr()
        .expect("待受アドレスを取得できるはずです");
    TcpStream::connect(address).expect("親名前空間から接続できるはずです");
    let script = format!("echo hi > /dev/tcp/127.0.0.1/{}", address.port());
    let wrapped = sandbox
        .wrap(CommandSpec {
            program: "bash".to_owned(),
            args: vec!["-c".to_owned(), script],
            cwd: None,
            extra_env: Vec::new(),
        })
        .expect("コマンドを包めるはずです");

    assert!(
        !run(wrapped).status.success(),
        "隔離名前空間からの接続は失敗するはずです"
    );
}

// Given: 書き込み可能な作業領域、ホストの一時ディレクトリと `/tmp` / When: それぞれへファイルを作成 /
// Then: 作業領域だけホストへ反映される。bubblewrap の `/tmp` は私的な書き込み先なので成功し、
// Seatbelt では拒否される
#[ignore = "needs the platform sandbox backend"]
#[test]
fn writes_are_scoped_to_workspace() {
    let workspace = workspace();
    let sandbox = platform::detect_at(workspace.path());
    let inside = workspace.path().join("inside.txt");
    let host_dir = tempdir().unwrap();
    let host = host_dir.path().canonicalize().unwrap().join("outside.txt");
    let tmp = format!("/tmp/evorch-sandbox-test-{}", std::process::id());

    success(sh(
        sandbox.as_ref(),
        &format!("printf inside > '{}'", inside.display()),
    ));
    assert_eq!(
        fs::read_to_string(inside).expect("作業領域のファイルを読めるはずです"),
        "inside"
    );
    let denied = sh(
        sandbox.as_ref(),
        &format!("printf outside > '{}'", host.display()),
    );
    assert!(!denied.status.success(), "{denied:?}");
    assert!(!host.exists(), "外部パスはホストへ反映されないはずです");
    let private = sh(sandbox.as_ref(), &format!("printf outside > '{tmp}'"));
    assert_eq!(
        private.status.success(),
        CONTRACT.scratch_at_tmp,
        "{private:?}"
    );
    assert!(
        !Path::new(&tmp).exists(),
        "外部パスはホストへ反映されないはずです"
    );
}

// Given: one sandbox, and a second one with its own scratch / When: a command writes to its
// `$TMPDIR` and later commands read it / Then: the same sandbox's next call sees the file (also at
// `/tmp` where the scratch is mounted there), the other sandbox does not, and a relative cwd is
// the workspace
#[ignore = "needs the platform sandbox backend"]
#[test]
fn scratch_survives_calls_and_relative_cwd_is_workspace_based() {
    let workspace = workspace();
    let sandbox = platform::detect_at(workspace.path());
    let command = |script: &str| CommandSpec {
        cwd: Some(".".into()),
        ..shell(script)
    };
    let first = run(sandbox
        .wrap(command(
            "pwd; printf retained > \"$TMPDIR/evorch-retained\"",
        ))
        .unwrap());
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&first.stdout).trim(),
        workspace.path().to_str().unwrap()
    );
    let read = if CONTRACT.scratch_at_tmp {
        "cat \"$TMPDIR/evorch-retained\" /tmp/evorch-retained"
    } else {
        "cat \"$TMPDIR/evorch-retained\""
    };
    let second = run(sandbox.wrap(command(read)).unwrap());
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let expected: &[u8] = if CONTRACT.scratch_at_tmp {
        b"retainedretained"
    } else {
        b"retained"
    };
    assert_eq!(second.stdout, expected);
    let other = platform::detect_at(workspace.path());
    assert!(
        !run(other
            .wrap(command("test -e \"$TMPDIR/evorch-retained\""))
            .unwrap())
        .status
        .success()
    );
}

// Given: two sandboxes configured with one scratch directory / When: one writes through
// $TMPDIR and the other reads it through the host path (and /tmp where the scratch is mounted
// there) / Then: all see one file, which the host also sees at the same path
#[ignore = "needs the platform sandbox backend"]
#[test]
fn configured_scratch_is_shared_at_its_host_path_and_tmp() {
    let workspace = workspace();
    let root = sandbox::ScratchRoot::ephemeral().unwrap();
    let scratch = root.prepare("t-thread").unwrap();
    let detect = || {
        platform::detect(SandboxConfig::new(workspace.path().to_path_buf()).scratch_dir(&scratch))
    };
    // bubblewrap's private HOME always has a Cargo home; Seatbelt's gets one only as a link.
    let home = match CONTRACT.backend {
        Backend::Bubblewrap => "$HOME/.cargo",
        Backend::Seatbelt => "$HOME",
    };
    let first = run(detect()
        .wrap(shell(format!(
            "test \"$TMPDIR\" = '{}' && test -d \"{home}\" && printf shared > \"$TMPDIR/note\"",
            scratch.display()
        )))
        .unwrap());
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(fs::read_to_string(scratch.join("note")).unwrap(), "shared");
    let (read, expected): (String, &[u8]) = if CONTRACT.scratch_at_tmp {
        (
            format!("cat '{}/note' /tmp/note", scratch.display()),
            b"sharedshared",
        )
    } else {
        (format!("cat '{}/note'", scratch.display()), b"shared")
    };
    let second = run(detect().wrap(shell(read)).unwrap());
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(second.stdout, expected);
}

// Given: the host tool output root mounted read-only, as the tool executor does / When: a
// sandboxed evorch writes its outputs below $EVORCH_OUTPUT_DIR / Then: they land in the scratch
#[ignore = "needs the platform sandbox backend"]
#[test]
fn nested_evorch_outputs_go_to_the_writable_scratch() {
    let workspace = workspace();
    let host_outputs = tempdir().unwrap();
    let sandbox = platform::detect(
        SandboxConfig::new(workspace.path().to_path_buf()).ro_bind(host_outputs.path()),
    );
    let output = sh(
        sandbox.as_ref(),
        &format!(
            "test ! -w '{}' && test \"$EVORCH_OUTPUT_DIR\" = \"$TMPDIR\" && mkdir \"$EVORCH_OUTPUT_DIR/evorch-output-probe\"",
            host_outputs.path().display()
        ),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[ignore = "needs the platform sandbox backend"]
#[test]
fn cargo_cache_is_readable_without_credentials_and_cannot_be_modified() {
    let workspace = workspace();
    let cache = tempdir().unwrap();
    fs::create_dir_all(cache.path().join("registry/src")).unwrap();
    fs::write(
        cache.path().join("registry/src/cached"),
        "cached dependency",
    )
    .unwrap();
    fs::write(cache.path().join("credentials.toml"), "private credential").unwrap();
    let sandbox = platform::detect(
        SandboxConfig::new(workspace.path().to_path_buf()).cargo_cache(cache.path()),
    );
    let result = run(sandbox.wrap(CommandSpec {
        program: "sh".into(),
        args: vec!["-c".into(), "cat \"$CARGO_HOME/registry/src/cached\"; test ! -e \"$CARGO_HOME/credentials.toml\" && test ! -e \"$HOME/.cargo/credentials.toml\" && ! touch \"$CARGO_HOME/registry/src/forbidden\" && touch \"$CARGO_HOME/.package-cache\"".into()],
        cwd: None, extra_env: Vec::new(),
    }).unwrap());
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(result.stdout, b"cached dependency");
    assert!(!cache.path().join("registry/src/forbidden").exists());
}

#[ignore = "needs the platform sandbox backend and the host's Cargo dependency cache"]
#[test]
fn cargo_builds_cached_dependency_offline_inside_sandbox() {
    let workspace = workspace();
    fs::write(workspace.path().join("Cargo.toml"), "[workspace]\n[package]\nname = \"evorch-sandbox-offline-probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[dependencies]\nserde = \"1\"\n").unwrap();
    fs::create_dir(workspace.path().join("src")).unwrap();
    fs::write(workspace.path().join("src/main.rs"), "fn main() { let _: Option<serde::de::IgnoredAny> = None; println!(\"offline build ok\"); }").unwrap();
    // The repository's lock pins the serde the host cache holds, which a fresh resolution may
    // refuse once that version is yanked.
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock"),
        workspace.path().join("Cargo.lock"),
    )
    .unwrap();
    let sandbox = platform::detect_at(workspace.path());
    let output = run(sandbox
        .wrap(CommandSpec {
            program: "cargo".into(),
            args: vec!["run".into(), "--offline".into(), "--quiet".into()],
            cwd: Some(".".into()),
            extra_env: Vec::new(),
        })
        .unwrap());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"offline build ok\n");
}

// Given: allowed directories under the host's /tmp, declared to one read-only and one
// read-write sandbox / When: commands run before and after the declaration changes /
// Then: read-only allows reads but not writes, read-write allows both, and a removed
// directory or one that no longer exists is not visible and does not fail the command
#[ignore = "needs the platform sandbox backend"]
#[test]
fn allowed_directories_follow_access_and_the_current_declaration() {
    let workspace = workspace();
    let allowed_dir = tempdir().unwrap();
    let allowed = allowed_dir.path().canonicalize().unwrap();
    fs::write(allowed.join("reference.txt"), "allowed-reference").unwrap();
    let missing = allowed.join("deleted-later");
    fs::create_dir(&missing).unwrap();
    let paths = LivePaths::new(vec![allowed.clone(), missing.clone()]);
    fs::remove_dir(&missing).unwrap();
    let sandbox = |access| {
        platform::detect(SandboxConfig::from_boundary(
            SandboxBoundary::new(workspace.path().to_path_buf())
                .with_allowed(paths.clone(), access),
        ))
    };
    let read_only = sandbox(PathAccess::ReadOnly);
    let read_write = sandbox(PathAccess::ReadWrite);
    let reference = allowed.join("reference.txt");

    let read = sh(
        read_only.as_ref(),
        &format!("cat '{}'", reference.display()),
    );
    assert!(
        read.status.success(),
        "{}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&read.stdout), "allowed-reference");
    let denied = sh(
        read_only.as_ref(),
        &format!("printf ro > '{}'", allowed.join("ro.txt").display()),
    );
    assert!(!denied.status.success());
    assert!(!allowed.join("ro.txt").exists());
    let written = sh(
        read_write.as_ref(),
        &format!("printf rw > '{}'", allowed.join("rw.txt").display()),
    );
    assert!(
        written.status.success(),
        "{}",
        String::from_utf8_lossy(&written.stderr)
    );
    assert_eq!(fs::read_to_string(allowed.join("rw.txt")).unwrap(), "rw");

    paths.set(Vec::new());

    for sandbox in [&read_only, &read_write] {
        let hidden = sh(
            sandbox.as_ref(),
            &format!("test ! -e '{}'", reference.display()),
        );
        assert!(
            hidden.status.success(),
            "{}",
            String::from_utf8_lossy(&hidden.stderr)
        );
    }
}

fn survives_its_creator_thread(sandbox: &dyn Sandbox) {
    let ledger = SpawnLedger::new();
    let spec = CommandSpec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "echo READY; read gate; exit 0".into()],
        cwd: None,
        extra_env: Vec::new(),
    };
    let mut session = std::thread::scope(|scope| {
        scope
            .spawn(|| OwnedSession::spawn_sandboxed(Some(&ledger), sandbox, spec).unwrap())
            .join()
            .unwrap()
    });
    let mut stdout = BufReader::new(session.take_stdout().unwrap());
    let mut line = String::new();
    assert!(stdout.read_line(&mut line).unwrap() > 0);
    assert_eq!(line.trim(), "READY");
    assert!(session.try_wait().unwrap().is_none());
    session.take_stdin().unwrap().write_all(b"GO\n").unwrap();
    assert_eq!(session.wait().unwrap().code(), Some(0));
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );
}

#[test]
fn a_direct_session_survives_the_retirement_of_the_thread_that_created_it() {
    survives_its_creator_thread(&sandbox::DirectSandbox::new_unchecked());
}

#[ignore = "needs the platform sandbox backend"]
#[test]
fn a_sandboxed_session_survives_the_retirement_of_the_thread_that_created_it() {
    let workspace = workspace();
    survives_its_creator_thread(platform::detect_at(workspace.path()).as_ref());
}

// Given: an owner holding a file opened without close-on-exec and one end of a connected socket
// pair / When: a sandboxed command checks those descriptor numbers / Then: neither reaches it, while
// its standard input (the positive control) does.
#[ignore = "needs the platform sandbox backend"]
#[test]
fn inheritable_descriptors_do_not_reach_a_sandboxed_command() {
    use std::os::fd::IntoRawFd as _;
    let workspace = workspace();
    let sandbox = platform::detect_at(workspace.path());
    fs::write(workspace.path().join("f"), "content").unwrap();
    let file = fs::File::open(workspace.path().join("f"))
        .unwrap()
        .into_raw_fd();
    let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let socket = socket.into_raw_fd();
    for fd in [file, socket] {
        // SAFETY: clears close-on-exec on descriptors this test owns.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
    }
    let script = r#"for fd; do if (exec 9<&"$fd") 2>/dev/null; then echo "$fd"; fi; done"#;
    let mut args = vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()];
    args.extend([0, file, socket].map(|fd| fd.to_string()));
    let output = run(sandbox
        .wrap(CommandSpec {
            program: "/bin/sh".into(),
            args,
            cwd: None,
            extra_env: Vec::new(),
        })
        .unwrap());
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "0\n");
    // SAFETY: closes the descriptors this test opened.
    unsafe {
        libc::close(file);
        libc::close(socket);
    }
}
