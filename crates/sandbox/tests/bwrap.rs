#![cfg(unix)]
//! bubblewrap の実プロセス隔離を検証します。

#[path = "bwrap/home_mirrors.rs"]
mod home_mirrors;

use std::{
    fs,
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

use sandbox::{
    BwrapSandbox, CommandSpec, LivePaths, PathAccess, Sandbox, SandboxBoundary, SandboxConfig,
    WrappedCommand,
};
use tempfile::{TempDir, tempdir, tempdir_in};

fn workspace() -> TempDir {
    tempdir_in(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .expect("作業領域を作成できるはずです")
}

/// Runs through the typed owner, which also hands bwrap the descriptors of pinned sources.
fn run(wrapped: WrappedCommand) -> Output {
    let mut command = wrapped.to_owned_command();
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    sandbox::owned::OwnedSession::spawn(&mut command)
        .and_then(|session| session.output(None))
        .expect("隔離コマンドを起動できるはずです")
}

#[ignore = "bwrap 実行環境が必要"]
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
    let sandbox = BwrapSandbox::detect(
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
#[ignore = "bwrap 実行環境が必要"]
#[test]
fn credentials_are_isolated() {
    if std::env::var_os("EVORCH_BWRAP_CHILD").is_none() {
        let output =
            Command::new(std::env::current_exe().expect("テスト実行ファイルを取得できるはずです"))
                .args([
                    "--exact",
                    "credentials_are_isolated",
                    "--nocapture",
                    "--include-ignored",
                ])
                .env("EVORCH_BWRAP_CHILD", "1")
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
    let sandbox = BwrapSandbox::detect(SandboxConfig::new(workspace.path().to_path_buf()))
        .expect("bwrap 実行環境が必要です");
    let outside = tempdir().expect("資格情報領域を作成できるはずです");
    let credential = outside.path().join("credentials.json");
    fs::write(&credential, "secret-file").expect("資格情報 fixture を書けるはずです");
    fs::set_permissions(&credential, fs::Permissions::from_mode(0o600))
        .expect("権限を設定できるはずです");
    let script = format!(
        "cat '{}' 2>/dev/null || true; printf %s \"$FAKE_API_KEY\"",
        credential.display()
    );
    let command = CommandSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), script],
        cwd: None,
        extra_env: Vec::new(),
    };
    let network = sandbox.with_network_access().unwrap();
    for sandbox in [&sandbox as &dyn Sandbox, network.as_ref()] {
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
#[ignore = "bwrap 実行環境が必要"]
#[test]
fn network_is_denied() {
    let workspace = workspace();
    let sandbox = BwrapSandbox::detect(SandboxConfig::new(workspace.path().to_path_buf()))
        .expect("bwrap 実行環境が必要です");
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

// Given: 書き込み可能な作業領域と外部パス / When: 両方へファイルを作成 / Then: 作業領域だけホストへ反映される
#[ignore = "bwrap 実行環境が必要"]
#[test]
fn writes_are_scoped_to_workspace() {
    let workspace = workspace();
    let sandbox = BwrapSandbox::detect(SandboxConfig::new(workspace.path().to_path_buf()))
        .expect("bwrap 実行環境が必要です");
    let inside = workspace.path().join("inside.txt");
    let outside = format!("/tmp/evorch-bwrap-test-{}", std::process::id());
    let script = format!(
        "printf inside > '{}'; printf outside > '{outside}'",
        inside.display()
    );
    let wrapped = sandbox
        .wrap(CommandSpec {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), script],
            cwd: None,
            extra_env: Vec::new(),
        })
        .expect("コマンドを包めるはずです");

    let output = run(wrapped);
    assert!(
        output.status.success(),
        "隔離シェルが成功するはずです: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(inside).expect("作業領域のファイルを読めるはずです"),
        "inside"
    );
    assert!(
        !Path::new(&outside).exists(),
        "外部パスはホストへ反映されないはずです"
    );
}

#[ignore = "bwrap 実行環境が必要"]
#[test]
fn scratch_survives_calls_and_relative_cwd_is_workspace_based() {
    let workspace = workspace();
    let sandbox = BwrapSandbox::detect(SandboxConfig::new(workspace.path().to_path_buf())).unwrap();
    let command = |script: &str| CommandSpec {
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: Some(".".into()),
        extra_env: Vec::new(),
    };
    let first = run(sandbox
        .wrap(command("pwd; printf retained > /tmp/evorch-retained"))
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
    let second = run(sandbox.wrap(command("cat /tmp/evorch-retained")).unwrap());
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(second.stdout, b"retained");
    let other = BwrapSandbox::detect(SandboxConfig::new(workspace.path().to_path_buf())).unwrap();
    assert!(
        !run(other.wrap(command("test -e /tmp/evorch-retained")).unwrap())
            .status
            .success()
    );
}

// Given: two sandboxes configured with one scratch directory / When: one writes through
// $TMPDIR and the other reads it through the host path and /tmp / Then: all see one file,
// which the host also sees at the same path
#[ignore = "bwrap 実行環境が必要"]
#[test]
fn configured_scratch_is_shared_at_its_host_path_and_tmp() {
    let workspace = workspace();
    let root = sandbox::ScratchRoot::ephemeral().unwrap();
    let scratch = root.prepare("t-thread").unwrap();
    let detect = || {
        BwrapSandbox::detect(
            SandboxConfig::new(workspace.path().to_path_buf()).scratch_dir(&scratch),
        )
        .unwrap()
    };
    let command = |script: String| CommandSpec {
        program: "sh".into(),
        args: vec!["-c".into(), script],
        cwd: None,
        extra_env: Vec::new(),
    };
    let first = run(detect()
        .wrap(command(format!(
            "test \"$TMPDIR\" = '{}' && test -d \"$HOME/.cargo\" && printf shared > \"$TMPDIR/note\"",
            scratch.display()
        )))
        .unwrap());
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(fs::read_to_string(scratch.join("note")).unwrap(), "shared");
    let second = run(detect()
        .wrap(command(format!(
            "cat '{}/note' /tmp/note",
            scratch.display()
        )))
        .unwrap());
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(second.stdout, b"sharedshared");
}

// Given: the host tool output root mounted read-only, as the tool executor does / When: a
// sandboxed evorch writes its outputs below $EVORCH_OUTPUT_DIR / Then: they land in the scratch
#[ignore = "bwrap 実行環境が必要"]
#[test]
fn nested_evorch_outputs_go_to_the_writable_scratch() {
    let workspace = workspace();
    let host_outputs = tempdir().unwrap();
    let sandbox = BwrapSandbox::detect(
        SandboxConfig::new(workspace.path().to_path_buf()).ro_bind(host_outputs.path()),
    )
    .unwrap();
    let output = sh(
        &sandbox,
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

#[ignore = "bwrap 実行環境が必要"]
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
    let sandbox = BwrapSandbox::detect(
        SandboxConfig::new(workspace.path().to_path_buf()).cargo_cache(cache.path()),
    )
    .unwrap();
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

#[ignore = "bwrap とホストの Cargo 依存キャッシュが必要"]
#[test]
fn cargo_builds_cached_dependency_offline_inside_sandbox() {
    let workspace = workspace();
    fs::write(workspace.path().join("Cargo.toml"), "[workspace]\n[package]\nname = \"evorch-sandbox-offline-probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[dependencies]\nserde = \"1\"\n").unwrap();
    fs::create_dir(workspace.path().join("src")).unwrap();
    fs::write(workspace.path().join("src/main.rs"), "fn main() { let _: Option<serde::de::IgnoredAny> = None; println!(\"offline build ok\"); }").unwrap();
    let sandbox = BwrapSandbox::detect(SandboxConfig::new(workspace.path().to_path_buf())).unwrap();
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

fn sh(sandbox: &BwrapSandbox, script: &str) -> Output {
    run(sandbox
        .wrap(CommandSpec {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            cwd: None,
            extra_env: Vec::new(),
        })
        .expect("コマンドを包めるはずです"))
}

// Given: allowed directories under the host's /tmp, declared to one read-only and one
// read-write sandbox / When: commands run before and after the declaration changes /
// Then: read-only allows reads but not writes, read-write allows both, and a removed
// directory or one that no longer exists is not visible and does not fail the command
#[ignore = "bwrap 実行環境が必要"]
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
        BwrapSandbox::detect(SandboxConfig::from_boundary(
            SandboxBoundary::new(workspace.path().to_path_buf())
                .with_allowed(paths.clone(), access),
        ))
        .expect("bwrap 実行環境が必要です")
    };
    let read_only = sandbox(PathAccess::ReadOnly);
    let read_write = sandbox(PathAccess::ReadWrite);
    let reference = allowed.join("reference.txt");

    let read = sh(&read_only, &format!("cat '{}'", reference.display()));
    assert!(
        read.status.success(),
        "{}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&read.stdout), "allowed-reference");
    let denied = sh(
        &read_only,
        &format!("printf ro > '{}'", allowed.join("ro.txt").display()),
    );
    assert!(!denied.status.success());
    assert!(!allowed.join("ro.txt").exists());
    let written = sh(
        &read_write,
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
        let hidden = sh(sandbox, &format!("test ! -e '{}'", reference.display()));
        assert!(
            hidden.status.success(),
            "{}",
            String::from_utf8_lossy(&hidden.stderr)
        );
    }
}
