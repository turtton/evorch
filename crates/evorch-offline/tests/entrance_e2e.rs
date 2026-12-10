//! The installed entrance (ADR 0045 19b-C): the real `evorch` CLI handing `maintenance`, `inspect`,
//! `eval clean` and `benchmark` to the real `evorch-offline` beside it.
//!
//! The other tests of this package call the library or the `evorch-offline` binary directly; what
//! only the entrance can show is tested here, on an installation laid out like a distribution
//! (a directory holding `evorch`, `evorch-offline` and the guard bundle that binds the latter):
//! the helper is found beside the CLI and nowhere else (no `PATH`), a missing or unrunnable helper
//! is an error and not a fallback, standard streams and exit status are the helper's, the CLI
//! replaces itself (so killing it ends the tool and its lock), and the CLI needs no guard
//! bundle while the helper refuses to work without a matching one.
//!
//! The CLI is another package's executable. `EVORCH_ENTRANCE_CLI_EXE` names it, and
//! `EVORCH_ENTRANCE_CORE_EXE` names the real `evorch-core` of the broken-bundle case; both are
//! set from the build metadata of the run (`scripts/guard-cargo.sh`, CI, the Nix test check)
//! and a missing one FAILS these tests: they are never skipped. To run them by hand:
//! `export EVORCH_ENTRANCE_CLI_EXE=<target dir>/debug/evorch` and
//! `EVORCH_ENTRANCE_CORE_EXE=<target dir>/debug/evorch-core` after building both.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use storage::{Storage, StorageConfig, try_exclusive};

fn required_env(name: &str) -> PathBuf {
    std::env::var_os(name).map(PathBuf::from).unwrap_or_else(|| {
        panic!(
            "{name} is not set. The entrance tests need the real executable of another package; \
             export it from the build metadata (scripts/guard-cargo.sh does) or build it and name it. \
             They are never skipped."
        )
    })
}

fn offline_source() -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_BIN_EXE_evorch-offline").expect("CARGO_BIN_EXE_evorch-offline"),
    )
}

/// A directory laid out like an installation.
struct Install {
    _root: tempfile::TempDir,
    bin: PathBuf,
    home: PathBuf,
    /// A short directory for the runtime (sockets) of a real core; `home/run` otherwise.
    short_runtime: Option<test_socket_dir::SocketDir>,
}

impl Install {
    /// `evorch`, and with `helper` also `evorch-offline` bound to a guard bundle beside it.
    fn new(helper: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let bin = base.join("bin");
        let home = base.join("home");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::copy(required_env("EVORCH_ENTRANCE_CLI_EXE"), bin.join("evorch")).unwrap();
        if helper {
            let offline = bin.join("evorch-offline");
            std::fs::copy(offline_source(), &offline).unwrap();
            test_support::guard_bundle::bind_copy(&offline, "offline").unwrap();
        }
        Self {
            _root: root,
            bin,
            home,
            short_runtime: None,
        }
    }

    /// Like `new`, with a runtime directory that is short enough to hold a core's sockets.
    fn with_core_runtime(helper: bool) -> Self {
        let mut install = Self::new(helper);
        install.short_runtime = Some(test_socket_dir::SocketDir::new());
        install
    }

    /// The runtime directory (`XDG_RUNTIME_DIR`) of the commands of this installation.
    fn run_dir(&self) -> PathBuf {
        self.short_runtime
            .as_ref()
            .map_or_else(|| self.home.join("run"), |dir| dir.path().to_path_buf())
    }

    fn cli(&self) -> PathBuf {
        self.bin.join("evorch")
    }

    fn offline(&self) -> PathBuf {
        self.bin.join("evorch-offline")
    }

    /// `program` with a clean environment of this installation: no inherited guard bundle
    /// (the helper must find its own), an empty `PATH` unless a test gives one, and a home
    /// whose configuration and runtime directories a refused command must not create.
    fn command(&self, program: &Path, path: Option<&Path>) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", path.unwrap_or(&self.home.join("no-path")))
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_CACHE_HOME", self.home.join("cache"))
            .env("XDG_RUNTIME_DIR", self.run_dir());
        command
    }

    fn through_cli(&self, args: &[&str]) -> Output {
        self.command(&self.cli(), None).args(args).output().unwrap()
    }

    fn directly(&self, args: &[&str]) -> Output {
        self.command(&self.offline(), None)
            .args(args)
            .output()
            .unwrap()
    }
}

/// A current-format database (its lease file exists, as after any run of evorch).
fn database(dir: &Path) -> PathBuf {
    let db = dir.join("events.db");
    Storage::open(StorageConfig {
        db_path: db.clone(),
        ..Default::default()
    })
    .unwrap()
    .close();
    db
}

/// stdout with the one field that differs between two runs of the same command (a duration).
fn without_timing(stdout: &[u8]) -> Vec<u8> {
    fn strip(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                map.remove("elapsed_seconds");
                map.values_mut().for_each(strip);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    match serde_json::from_slice::<serde_json::Value>(stdout) {
        Ok(mut value) => {
            strip(&mut value);
            serde_json::to_vec(&value).unwrap()
        }
        Err(_) => stdout.to_vec(),
    }
}

fn same_result(entrance: &Output, direct: &Output, what: &str) {
    assert_eq!(
        entrance.status.code(),
        direct.status.code(),
        "{what}: exit status"
    );
    assert_eq!(
        without_timing(&entrance.stdout),
        without_timing(&direct.stdout),
        "{what}: stdout"
    );
    assert_eq!(entrance.stderr, direct.stderr, "{what}: stderr");
}

// Given: an installation / When: each local tool is run through the CLI and through the helper
// itself / Then: stdout, stderr and the exit status are identical, with no wrapper output.
#[test]
fn every_local_tool_gives_the_same_result_through_the_cli_as_directly() {
    let install = Install::new(true);
    let db = database(&install.home);
    let db = db.to_str().unwrap();
    let config = install.home.join("user-config");
    std::fs::create_dir_all(config.join("eval")).unwrap();
    let config = config.to_str().unwrap();

    let cases: Vec<(&str, Vec<&str>, Option<i32>)> = vec![
        (
            "maintenance preview",
            vec!["maintenance", "preview-task-progress-retention", "--db", db],
            Some(0),
        ),
        (
            "maintenance vacuum preview",
            vec!["maintenance", "vacuum", "--db", db],
            Some(0),
        ),
        (
            "maintenance refuses an option it does not know",
            vec!["maintenance", "vacuum", "--bogus"],
            Some(1),
        ),
        (
            "maintenance without a command",
            vec!["maintenance"],
            Some(1),
        ),
        (
            "inspect storage",
            vec!["inspect", "--db", db, "storage"],
            Some(0),
        ),
        (
            "inspect refuses an unknown command",
            vec!["inspect", "--db", db, "nothing"],
            Some(1),
        ),
        (
            "eval clean dry run",
            vec!["eval", "clean", "--dry-run", "--user-config", config],
            Some(0),
        ),
        ("benchmark without arguments", vec!["benchmark"], Some(1)),
        (
            "benchmark report of a record that is not there",
            vec!["benchmark", "report", "--record", "/nonexistent/record"],
            Some(1),
        ),
    ];
    for (what, args, code) in cases {
        let entrance = install.through_cli(&args);
        let direct = install.directly(&args);
        same_result(&entrance, &direct, what);
        assert_eq!(entrance.status.code(), code, "{what}: {entrance:?}");
        // Identical stderr is the check that the CLI added no output of its own (the tool itself
        // may log: a vacuum preview says that there is nothing to do).
    }
    // The commands that write JSON still write exactly one document.
    let output = install.through_cli(&["inspect", "--db", db, "storage"]);
    serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
    // A refused command touched neither a configuration nor a runtime directory: no core.
    assert!(!install.home.join("run").exists());
    assert!(!install.home.join("config").exists());
}

// `eval clean` shares one usage text with `eval run` / `eval report`, which the CLI prints itself:
// a bad `eval clean` line (answered by the helper) and a bad `eval run` line (answered by the
// CLI) show the same text.
#[test]
fn eval_clean_and_the_core_eval_commands_share_one_usage_text() {
    let install = Install::new(true);
    let clean = install.through_cli(&["eval", "clean", "--unknown"]);
    let core = install.through_cli(&["eval", "unknown"]);
    assert_eq!(clean.status.code(), Some(1));
    assert_eq!(core.status.code(), Some(1));
    assert!(!clean.stderr.is_empty());
    assert_eq!(clean.stderr, core.stderr);
    assert!(!install.home.join("run").exists(), "no core was looked for");
}

// Given: a helper beside the CLI and another one earlier on PATH / When: the command runs /
// Then: only the one beside the CLI is used. And without one beside it, the one on PATH is not.
#[test]
fn the_helper_is_found_beside_the_cli_and_never_through_path() {
    let install = Install::new(true);
    let db = database(&install.home);
    let db = db.to_str().unwrap();
    let marker = install.home.join("fake-ran");
    let decoy_dir = install.home.join("decoy");
    std::fs::create_dir_all(&decoy_dir).unwrap();
    let decoy = decoy_dir.join("evorch-offline");
    std::fs::write(
        &decoy,
        format!("#!/bin/sh\necho decoy > '{}'\nexit 77\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o755)).unwrap();

    let args = ["maintenance", "vacuum", "--db", db];
    let with_beside = install
        .command(&install.cli(), Some(&decoy_dir))
        .args(args)
        .output()
        .unwrap();
    assert_eq!(with_beside.status.code(), Some(0), "{with_beside:?}");
    assert!(!marker.exists(), "the helper on PATH ran");

    std::fs::remove_file(install.offline()).unwrap();
    let without = install
        .command(&install.cli(), Some(&decoy_dir))
        .args(args)
        .output()
        .unwrap();
    assert_eq!(without.status.code(), Some(1), "{without:?}");
    assert!(!marker.exists(), "the helper on PATH ran as a fallback");
    assert!(without.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&without.stderr);
    assert!(
        stderr.contains("evorch-offline") && stderr.contains("does not exist"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&install.bin.display().to_string()),
        "the message names where the helper was looked for: {stderr}"
    );
}

// Given: a missing helper, then one that cannot run / When: a local tool is requested / Then:
// exit status 1 with a message, no output on stdout, no core started, nothing created.
#[test]
fn a_missing_or_unrunnable_helper_is_an_error_and_starts_no_core() {
    let install = Install::new(false);
    let db = database(&install.home);
    let before = std::fs::read(&db).unwrap();
    let args = [
        "maintenance",
        "vacuum",
        "--apply",
        "--db",
        db.to_str().unwrap(),
    ];

    let missing = install.through_cli(&args);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");
    assert!(missing.stdout.is_empty());
    assert!(!missing.stderr.is_empty());

    // Present but not executable.
    std::fs::write(install.offline(), b"not a program").unwrap();
    std::fs::set_permissions(install.offline(), std::fs::Permissions::from_mode(0o644)).unwrap();
    let unrunnable = install.through_cli(&args);
    assert_eq!(unrunnable.status.code(), Some(1), "{unrunnable:?}");
    assert!(unrunnable.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&unrunnable.stderr);
    assert!(stderr.contains("cannot start"), "{stderr}");

    // Executable, but not an executable image and with no interpreter line. `execvp` would run it
    // through `/bin/sh` (it would exit 42 here); the CLI never uses a shell.
    let marker = install.home.join("a-shell-ran-this");
    std::fs::write(
        install.offline(),
        format!("touch '{}'\nexit 42\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(install.offline(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let not_an_image = install.through_cli(&args);
    assert_eq!(not_an_image.status.code(), Some(1), "{not_an_image:?}");
    assert!(not_an_image.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&not_an_image.stderr);
    assert!(stderr.contains("cannot start"), "{stderr}");
    assert!(!marker.exists(), "a shell ran the helper");

    assert_eq!(std::fs::read(&db).unwrap(), before, "the database changed");
    assert!(!install.home.join("run").exists(), "a core was started");
    assert!(!install.home.join("config").exists());
}

// The CLI binds nothing and starts no guarded child: it parses a command line without any guard
// bundle, whatever the environment says. The helper is the caller: a bundle that is missing or
// does not match its executable stops it before it touches the database, and no variable
// supplies one.
#[test]
fn the_cli_needs_no_bundle_but_the_helper_refuses_to_work_without_a_matching_one() {
    let install = Install::new(true);
    let db = database(&install.home);
    let db_arg = db.to_str().unwrap();

    // The CLI beside no bundle at all: usage and refused options work.
    let bare = tempfile::tempdir().unwrap();
    let bare_cli = bare.path().join("evorch");
    std::fs::copy(install.cli(), &bare_cli).unwrap();
    let help = install
        .command(&bare_cli, None)
        .arg("--help")
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&help.stderr).contains("usage: evorch"),
        "{help:?}"
    );
    let refused = install
        .command(&bare_cli, None)
        .args(["run", "--db", "x"])
        .env("EVORCH_PROCESS_GUARD_BUNDLE", "/missing")
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("--db is not accepted"),
        "the CLI parses a command line without a guard bundle: {refused:?}"
    );

    let apply = ["maintenance", "vacuum", "--apply", "--db", db_arg];
    let before = std::fs::read(&db).unwrap();
    let intact = install.through_cli(&apply);
    assert_eq!(intact.status.code(), Some(0), "{intact:?}");

    // Mismatch: the manifest names another hash for the helper.
    let manifest = install.bin.join("guard-bundle.json");
    let good = std::fs::read(&manifest).unwrap();
    let mut bundle: serde_json::Value = serde_json::from_slice(&good).unwrap();
    bundle["callers"][0]["sha256"] = "0".repeat(64).into();
    replace_manifest(&manifest, &serde_json::to_vec(&bundle).unwrap());
    let backup_dir = tempfile::tempdir().unwrap();
    let backup = backup_dir.path().join("b.db");
    let apply_with_backup = [
        "maintenance",
        "vacuum",
        "--apply",
        "--backup",
        backup.to_str().unwrap(),
        "--db",
        db_arg,
    ];
    let good_bundle_in_env = std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE");
    for variant in [
        "mismatch",
        "missing",
        "mismatch with a good bundle in the environment",
    ] {
        if variant == "missing" {
            std::fs::remove_file(&manifest).unwrap();
        }
        let mut command = install.command(&install.cli(), None);
        if variant.contains("environment") {
            command.env(
                "EVORCH_PROCESS_GUARD_BUNDLE",
                good_bundle_in_env
                    .as_deref()
                    .expect("EVORCH_PROCESS_GUARD_BUNDLE for the test run"),
            );
        }
        let output = command.args(apply_with_backup).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{variant}: {output:?}");
        assert!(output.stdout.is_empty(), "{variant}");
        assert_eq!(
            output.stderr, b"evorch: process guard bundle validation failed\n",
            "{variant}"
        );
        assert!(
            !backup_dir.path().join("b.db").exists(),
            "{variant}: work started before the bundle was checked"
        );
    }
    drop(before);
}

fn replace_manifest(path: &Path, bytes: &[u8]) {
    let next = path.with_extension("new");
    std::fs::write(&next, bytes).unwrap();
    std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::rename(next, path).unwrap();
}

/// Opens the write end of `pipe` once `child` has opened the read end. Fails with the child's
/// output if it exits first, and after a minute.
fn open_when_read(pipe: &Path, child: &mut std::process::Child) -> std::fs::File {
    use std::os::unix::fs::OpenOptionsExt;

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(pipe)
        {
            Ok(writer) => return writer,
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {}
            Err(error) => panic!("opening {}: {error}", pipe.display()),
        }
        if let Some(status) = child.try_wait().unwrap() {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                std::io::Read::read_to_string(&mut pipe, &mut stderr).unwrap();
            }
            panic!("the tool ended ({status}) before it opened the sidebar: {stderr}");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the tool did not open the sidebar within a minute"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A named pipe: opening it for reading waits for the other side.
fn fifo(dir: &Path) -> PathBuf {
    let path = dir.join("sidebar.fifo");
    let status = Command::new("mkfifo").arg(&path).status().unwrap();
    assert!(status.success(), "mkfifo");
    path
}

// Given: `compact-events --apply` started through the CLI and stopped inside its critical section
// (it holds the maintenance lease and SQLite's exclusive lock) / When: the process the caller
// started is killed / Then: that process IS the helper (the CLI replaced itself, it did not
// spawn), and the operating system released the lease and the lock with it.
#[test]
fn killing_the_cli_kills_the_tool_and_releases_its_lease() {
    let install = Install::new(true);
    let db = database(&install.home);
    let root = install.home.join("ownership");
    let pipe = fifo(&install.home);
    let backup_dir = tempfile::tempdir().unwrap();
    let before = std::fs::read(&db).unwrap();
    let mut child = install
        .command(&install.cli(), None)
        .args(["maintenance", "compact-events", "--apply", "--db"])
        .arg(&db)
        .arg("--sidebar")
        .arg(&pipe)
        .arg("--backup")
        .arg(backup_dir.path().join("backup.db"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Opening the pipe for writing succeeds exactly when the tool has opened it for reading: it
    // is past both locks, and blocked until the writer is closed. The open does not block (a
    // pipe nobody reads yet is ENXIO), so a tool that ends first is seen and reported instead of
    // leaving this test waiting for it.
    let writer = open_when_read(&pipe, &mut child);

    let exe = std::fs::read_link(format!("/proc/{}/exe", child.id())).unwrap();
    assert_eq!(
        exe.file_name().unwrap(),
        "evorch-offline",
        "the process started as `evorch` is not the helper: the CLI spawned instead of replacing itself ({exe:?})"
    );
    assert!(
        try_exclusive(&db, &root).unwrap().is_none(),
        "the tool does not hold the lease"
    );

    child.kill().unwrap();
    child.wait().unwrap();
    drop(writer);

    let lease = try_exclusive(&db, &root).unwrap();
    assert!(lease.is_some(), "the killed tool left the lease behind");
    drop(lease);
    let connection = rusqlite::Connection::open(&db).unwrap();
    let integrity: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    drop(connection);
    assert!(
        std::fs::read(&db).unwrap() == before,
        "the killed apply changed the database file"
    );
}

// Given: a lease held by a core / When: an offline command is run through the CLI / Then: it is
// refused by the helper's own lease check (the CLI decides nothing from a socket), the same way
// as when it is run directly.
#[test]
fn an_offline_command_through_the_cli_is_refused_while_a_core_holds_the_lease() {
    let install = Install::new(true);
    let db = database(&install.home);
    let root = install.home.join("ownership");
    let core = storage::shared_with_wait(&db, &root, Duration::ZERO).unwrap();
    let before = std::fs::read(&db).unwrap();
    let args = [
        "maintenance",
        "vacuum",
        "--apply",
        "--db",
        db.to_str().unwrap(),
    ];

    let entrance = install.through_cli(&args);
    let direct = install.directly(&args);

    assert_eq!(entrance.status.code(), Some(1), "{entrance:?}");
    assert!(entrance.stdout.is_empty());
    assert_eq!(entrance.stderr, direct.stderr);
    assert_eq!(std::fs::read(&db).unwrap(), before);
    drop(core);
}

/// An installation with the CLI and the real core, the core bound to a guard bundle that does
/// not match it (a caller hash that is not the core's).
fn install_with_a_core_under_a_broken_bundle() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().canonicalize().unwrap();
    let bin = base.join("bin");
    let home = base.join("home");
    for dir in [&bin, &home, &base.join("project")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::copy(required_env("EVORCH_ENTRANCE_CLI_EXE"), bin.join("evorch")).unwrap();
    let core = bin.join("evorch-core");
    std::fs::copy(required_env("EVORCH_ENTRANCE_CORE_EXE"), &core).unwrap();
    let manifest = test_support::guard_bundle::bind_copy(&core, "core").unwrap();
    let mut bundle: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    bundle["callers"][0]["sha256"] = "0".repeat(64).into();
    replace_manifest(&manifest, &serde_json::to_vec(&bundle).unwrap());
    (root, bin, home)
}

fn clean_command(program: &Path, home: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", home.join("no-path"))
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .current_dir(home.parent().unwrap().join("project"))
        .stdin(Stdio::null());
    command
}

// (a) of the compatibility notes (docs/dev/single-core-integration.md): an online command under a
// broken guard bundle. The CLI no longer binds, so it parses its command line and goes looking
// for a core instead of stopping with the guard message first (exit status 1 both ways); the
// core binds itself, so the real core refuses to start under that bundle.
#[test]
fn an_online_command_under_a_broken_bundle_fails_because_the_core_does_not_start() {
    let (_root, bin, home) = install_with_a_core_under_a_broken_bundle();

    // The core: it refuses on its own, before it serves anything.
    let core = clean_command(&bin.join("evorch-core"), &home)
        .args(["--config-dir"])
        .arg(home.join("config"))
        .arg("--foreground")
        .output()
        .unwrap();
    assert_ne!(core.status.code(), Some(0), "{core:?}");
    assert!(
        String::from_utf8_lossy(&core.stderr).contains("process guard bundle validation failed"),
        "the core did not refuse for its bundle: {core:?}"
    );

    // The CLI: the same command line that the broken bundle used to stop at the CLI's own entry
    // is now parsed, and the failure is the core's: exit status 1, nothing on stdout.
    let output = clean_command(&bin.join("evorch"), &home)
        .args([
            "run",
            "--project",
            ".",
            "--role",
            "worker",
            "--prompt",
            "hello",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "cannot reach the evorch core (No such file or directory (os error 2)); evorch never works without it\n"
    );
    assert_ne!(
        output.stderr, b"evorch: process guard bundle validation failed\n",
        "the CLI itself does not check the bundle"
    );
}

// ---- the storage contracts and the exit codes, from the staged `evorch` ----------------------

use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use serde_json::json;

const MODEL: &str = "gpt-4o";
const CANDIDATE: &str = "gpt-4o-mini";
const KEY_ENV: &str = "EVORCH_TEST_ENTRANCE_KEY";

fn call(id: &str, model: &str, tool: &str, input: serde_json::Value) -> ScriptedResponse {
    ScriptedResponse::tool_call(id, model, 0, id, tool, [input.to_string()]).with_usage(2, 1)
}

fn text(id: &str, model: &str, text: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream(id, model, [text]).with_usage(2, 1)
}

fn mock(responses: Vec<ScriptedResponse>) -> StreamingMockOpenAi {
    StreamingMockOpenAi::spawn_with_models(
        responses,
        mock_openai::WriteMode::default(),
        vec![MODEL.into(), CANDIDATE.into()],
    )
}

/// The user configuration whose only provider is the mock one, routed for the two roles.
fn provider_config(dir: &Path, base_url: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        format!(
            r#"
[providers.local]
type = "openai-compatible"
api_protocol = "openai-completions"
base_url = "{base_url}"
api_key_env = "{KEY_ENV}"
models = ["{MODEL}", "{CANDIDATE}"]
default_model = "{MODEL}"
[[routing.routes.worker]]
profile = "local"
[[routing.routes.orchestrator]]
profile = "local"
[compaction]
context_window_tokens = 1000000
"#
        ),
    )
    .unwrap();
}

/// A fresh, empty models.dev cache where the cache home points, so that no process of the test
/// reaches the network for the catalog.
fn seed_catalog(cache_home: &Path) {
    let dir = cache_home.join("evorch");
    std::fs::create_dir_all(&dir).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(
        dir.join("models-dev.json"),
        format!("{{\"fetched_at\":{now},\"api\":{{}}}}"),
    )
    .unwrap();
}

/// The ambient `PATH`, for the commands that need `bwrap` and `sh` (the production sandbox of a
/// benchmark); the entrance tests above run with none.
fn ambient_path() -> PathBuf {
    PathBuf::from(std::env::var_os("PATH").expect("PATH"))
}

/// Every entry under `root` (relative path, bytes); links by their target.
fn tree_state(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().display().to_string();
            let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
            if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.push((name, target.to_string_lossy().into_owned().into_bytes()));
            } else if kind.is_dir() {
                out.push((format!("{name}/"), Vec::new()));
                walk(root, &path, out);
            } else if kind.is_file() {
                out.push((name, std::fs::read(&path).unwrap()));
            } else {
                out.push((name, b"<special file>".to_vec()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// A regular file standing where the settings database would be, with its access and
/// modification times set to one old instant: reading it moves the access time, writing it moves
/// the rest, so a changed stamp proves that something opened it (the same measurement as
/// `benchmark_e2e.rs`, which uses it on the library).
struct AccessSentinel {
    path: PathBuf,
    stamp: (std::time::SystemTime, std::time::SystemTime, u64),
}

impl AccessSentinel {
    const CONTENT: &[u8] = b"not a database, only a sentinel for open attempts";

    fn stamp_of(path: &Path) -> (std::time::SystemTime, std::time::SystemTime, u64) {
        let meta = std::fs::metadata(path).unwrap();
        (
            meta.accessed().unwrap(),
            meta.modified().unwrap(),
            meta.len(),
        )
    }

    fn new(path: &Path) -> Self {
        std::fs::write(path, Self::CONTENT).unwrap();
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(old)
                    .set_modified(old),
            )
            .unwrap();
        Self {
            path: path.to_path_buf(),
            stamp: Self::stamp_of(path),
        }
    }

    /// Call once: checking the content reads the file.
    fn untouched(&self) -> bool {
        Self::stamp_of(&self.path) == self.stamp
            && std::fs::read(&self.path).is_ok_and(|bytes| bytes == Self::CONTENT)
    }
}

/// Fails with a message of its own when the filesystem does not move the access time on a read
/// (a `noatime` mount): the measurement cannot work there, and that is not a regression.
fn require_atime_updates() {
    let dir = tempfile::tempdir().unwrap();
    let probe = AccessSentinel::new(&dir.path().join("probe"));
    let _ = std::fs::read(&probe.path).unwrap();
    assert!(
        AccessSentinel::stamp_of(&probe.path) != probe.stamp,
        "cannot run the open-attempt measurement: reading a file does not update its access time \
         on the filesystem of {} (a noatime mount?); this is the environment, not a failure of \
         the benchmark",
        dir.path().display()
    );
}

// Given: the staged `evorch` and `evorch-offline`, a mock provider, and a sentinel where the
// settings database would be / When: `benchmark record`, `replay` and `report` run through the CLI
// (the production sandbox, no direct-execution seam) / Then: each succeeds, the trial passes the
// trusted verifier, nothing opened the settings database or added a file to the user
// configuration, and no core was started.
#[test]
fn benchmark_through_the_cli_records_replays_and_reports_without_touching_the_settings_database() {
    require_atime_updates();
    let install = Install::new(true);
    seed_catalog(&install.home.join("cache"));
    let mock = mock(vec![
        call(
            "delegate",
            MODEL,
            "delegate",
            json!({"target":{"role":"worker","category":"quick"},"prompt":"Inspect the answer"}),
        ),
        text("worker", MODEL, "local complete"),
        text("root", MODEL, "full complete"),
        // The replay with the candidate model.
        call(
            "candidate-write",
            CANDIDATE,
            "write",
            json!({"path":"answer.txt","content":"good"}),
        ),
        text("candidate-final", CANDIDATE, "candidate complete"),
    ]);
    let work = install.home.join("benchmark");
    let fixture = work.join("fixture");
    std::fs::create_dir_all(fixture.join(".agents/evorch")).unwrap();
    std::fs::write(fixture.join("answer.txt"), "initial checkpoint contents").unwrap();
    std::fs::write(fixture.join("verify.sh"), "grep -qx good answer.txt\n").unwrap();
    std::fs::write(fixture.join(".gitignore"), "ignored.txt\n").unwrap();
    let user = work.join("user");
    provider_config(&user, &mock.base_url());
    let spec = work.join("task.json");
    std::fs::write(
        &spec,
        serde_json::to_vec_pretty(&json!({
            "fixture_dir": "fixture", "root_prompt": "Complete the fixed task with sequential worker delegation",
            "target": {"role":"worker", "category":"quick", "occurrence":1},
            "verifier": {"program":"sh", "args":["verify.sh"], "protected_paths":["verify.sh",".gitignore"], "allowed_changed_paths":["answer.txt"]},
            "budget": {"max_tokens":1000, "max_tool_calls":20, "timeout_seconds":300}
        }))
        .unwrap(),
    )
    .unwrap();
    // The lease files are directories (opening either as a file would fail) and the database is
    // the sentinel.
    for lease in [
        "evorch-events.db.maintenance-lock",
        "evorch-events.db.reclaim-lock",
        "evorch-events.db.improvement-lock",
    ] {
        std::fs::create_dir(user.join(lease)).unwrap();
    }
    // With no keychain the file credential store creates its directory and an empty file when
    // they are missing (a documented side effect, docs/cli-offline-tools.md); they exist here, as
    // they do for a user who has signed in, so that any other change is a failure.
    let credentials = user.join("credentials");
    std::fs::create_dir(&credentials).unwrap();
    std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        credentials.join("credentials.json"),
        br#"{"provider/api-key":"sentinel-secret"}"#,
    )
    .unwrap();
    std::fs::set_permissions(
        credentials.join("credentials.json"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let before = tree_state(&user);
    let database = AccessSentinel::new(&user.join("evorch-events.db"));
    let record_dir = work.join("record");
    let path = ambient_path();
    let run = |args: &[&str]| {
        install
            .command(&install.cli(), Some(&path))
            .env(KEY_ENV, "entrance-test-key")
            .args(args)
            .output()
            .unwrap()
    };
    let user_arg = user.to_str().unwrap();

    let recorded = run(&[
        "benchmark",
        "record",
        "--spec",
        spec.to_str().unwrap(),
        "--output",
        record_dir.to_str().unwrap(),
        "--user-config",
        user_arg,
    ]);
    assert_eq!(recorded.status.code(), Some(0), "{recorded:?}");
    assert!(
        String::from_utf8_lossy(&recorded.stdout).contains("Recorded benchmark at"),
        "{recorded:?}"
    );
    let replayed = run(&[
        "benchmark",
        "replay",
        "--record",
        record_dir.to_str().unwrap(),
        "--trial",
        "candidate-1",
        "--profile",
        "local",
        "--model",
        CANDIDATE,
        "--user-config",
        user_arg,
    ]);
    assert_eq!(replayed.status.code(), Some(0), "{replayed:?}");
    assert!(
        String::from_utf8_lossy(&replayed.stdout).contains("trusted verifier: pass"),
        "{replayed:?}"
    );
    let report = run(&[
        "benchmark",
        "report",
        "--record",
        record_dir.to_str().unwrap(),
    ]);
    assert_eq!(report.status.code(), Some(0), "{report:?}");
    assert!(
        String::from_utf8_lossy(&report.stdout).contains("candidate-1"),
        "{report:?}"
    );

    assert!(
        database.untouched(),
        "something opened the settings database during the benchmark"
    );
    let mut after = tree_state(&user);
    after.retain(|(name, _)| name != "evorch-events.db");
    assert!(
        after == before,
        "the benchmark changed or added a file under the user configuration directory"
    );
    assert!(
        !install.home.join("run").exists(),
        "a benchmark started a core"
    );
}

/// The schema of a database: every object's definition and the user version.
fn schema_of(db: &Path) -> (Vec<(String, String, Option<String>)>, i64) {
    let connection = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    let mut statement = connection
        .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
        .unwrap();
    let objects = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let version = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    (objects, version)
}

// Given: a current database / When: `inspect` commands run through the CLI / Then: they read it
// and change nothing: the database file is the same bytes, its schema and user version are the
// same, and no file but SQLite's own reader files appears beside it.
#[test]
fn inspect_through_the_cli_leaves_the_database_and_its_schema_as_they_were() {
    let install = Install::new(true);
    let db = database(&install.home);
    let before = std::fs::read(&db).unwrap();
    let schema = schema_of(&db);
    assert!(!schema.0.is_empty());
    let names = |dir: &Path| {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.ends_with("-wal") && !name.ends_with("-shm"))
            .collect();
        names.sort();
        names
    };
    let files = names(&install.home);

    for (args, success) in [
        (vec!["storage"], true),
        (vec!["storage", "--physical", "--top", "3"], true),
        (vec!["candidates"], true),
        (vec!["check-bodies", "--verify"], true),
        (vec!["events", "--around", "0"], false),
    ] {
        let output = install
            .command(&install.cli(), None)
            .arg("inspect")
            .arg("--db")
            .arg(&db)
            .args(&args)
            .output()
            .unwrap();
        if success {
            assert_eq!(
                output.status.code(),
                Some(0),
                "inspect {args:?}: {output:?}"
            );
        }
        assert!(
            std::fs::read(&db).unwrap() == before,
            "inspect {args:?} changed the database file"
        );
        assert!(
            schema_of(&db) == schema,
            "inspect {args:?} changed the schema"
        );
        assert_eq!(names(&install.home), files, "inspect {args:?} added a file");
    }
}

/// A real `evorch-core` running on a configuration directory, bound to its own guard bundle in a
/// directory of its own (the CLI that attaches to it needs none). It is stopped when dropped.
struct RunningCore {
    child: std::process::Child,
    _dir: tempfile::TempDir,
    config: PathBuf,
}

impl RunningCore {
    fn start(install: &Install, config: &Path, keys: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().canonicalize().unwrap().join("evorch-core");
        std::fs::copy(required_env("EVORCH_ENTRANCE_CORE_EXE"), &exe).unwrap();
        test_support::guard_bundle::bind_copy(&exe, "core").unwrap();
        let runtime = install.run_dir();
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(config).unwrap();
        let log = std::fs::File::create(dir.path().join("core.stderr")).unwrap();
        // The core probes for `bwrap` and starts its tools in it: it needs the ambient `PATH`.
        let path = ambient_path();
        let mut command = install.command(&exe, Some(&path));
        for (key, value) in keys {
            command.env(key, value);
        }
        let mut child = command
            .arg("--config-dir")
            .arg(config)
            .arg("--foreground")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .unwrap();
        // The core says `ready` on stdout once both listeners are bound; the pipe is drained
        // until it closes so the core never blocks on it.
        let stdout = child.stdout.take().unwrap();
        let (ready, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufRead::lines(std::io::BufReader::new(stdout)) {
                let Ok(line) = line else { break };
                let _ = ready.send(line);
            }
        });
        let started = lines.recv_timeout(Duration::from_secs(90));
        let core = Self {
            child,
            config: config.to_path_buf(),
            _dir: dir,
        };
        match started {
            Ok(line) if line.contains("\"status\":\"ready\"") => core,
            other => panic!(
                "the core did not become ready: {other:?}; stderr: {}",
                std::fs::read_to_string(core._dir.path().join("core.stderr")).unwrap_or_default()
            ),
        }
    }

    fn database(&self) -> PathBuf {
        self.config.join("evorch-events.db")
    }

    /// Asks the core to end (SIGTERM, as a service manager does) and waits for it, so that its
    /// leases are given back and its database is closed cleanly.
    fn stop(&mut self) {
        // SAFETY: a plain kill(2) on the child of this test.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the core did not end within a minute of SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for RunningCore {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// Given: a real core running on a configuration directory / When: `maintenance` preview and apply
// run through the CLI on its database / Then: both are refused (exit 1), nothing is written (no
// backup), and `inspect` still reads the database beside the core; once the core has ended the
// same preview succeeds, so the refusal was the core's lease and not the command line.
#[test]
fn maintenance_through_the_cli_is_refused_while_a_real_core_runs_and_inspect_still_reads() {
    let install = Install::with_core_runtime(true);
    let config = install.home.join("uc");
    let mut core = RunningCore::start(&install, &config, &[]);
    let db = core.database();
    let db_arg = db.to_str().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    let backup = backup_dir.path().join("backup.db");

    let preview = install.through_cli(&["maintenance", "vacuum", "--db", db_arg]);
    assert_eq!(preview.status.code(), Some(1), "preview: {preview:?}");
    assert!(preview.stdout.is_empty(), "preview: {preview:?}");
    // Refused for the core's lease, not for some other reason of a failing command.
    let in_use = "database is in use; stop all evorch processes";
    assert!(
        String::from_utf8_lossy(&preview.stderr).contains(in_use),
        "preview: {preview:?}"
    );
    let apply = install.through_cli(&[
        "maintenance",
        "compact-events",
        "--apply",
        "--backup",
        backup.to_str().unwrap(),
        "--db",
        db_arg,
    ]);
    assert_eq!(apply.status.code(), Some(1), "apply: {apply:?}");
    assert!(apply.stdout.is_empty(), "apply: {apply:?}");
    assert!(
        String::from_utf8_lossy(&apply.stderr).contains(in_use),
        "apply: {apply:?}"
    );
    assert!(!backup.exists(), "a refused apply made a backup");
    let inspect = install.through_cli(&["inspect", "--db", db_arg, "storage"]);
    assert_eq!(inspect.status.code(), Some(0), "inspect: {inspect:?}");

    core.stop();
    eprintln!(
        "preview: {}\napply: {}",
        String::from_utf8_lossy(&preview.stderr),
        String::from_utf8_lossy(&apply.stderr)
    );
    // A core that was asked to end leaves its WAL, which an offline command refuses for a reason
    // of its own; opening and closing the database checkpoints it, as "start evorch once and exit
    // cleanly" says, so that the control below can only differ from the refusals by the lease.
    Storage::open(StorageConfig {
        db_path: db.clone(),
        ..Default::default()
    })
    .unwrap()
    .close();
    let after = install.through_cli(&["maintenance", "vacuum", "--db", db_arg]);
    assert_eq!(
        after.status.code(),
        Some(0),
        "a preview once the core has ended: {after:?}"
    );
}

/// The staged CLI against a real core whose provider is the mock one: a core and the CLI share a
/// configuration directory (the CLI attaches to the core and starts none).
struct OnlineSetup {
    install: Install,
    _mock: StreamingMockOpenAi,
    core: RunningCore,
    config: PathBuf,
    project: PathBuf,
}

fn online_setup(responses: Vec<ScriptedResponse>) -> OnlineSetup {
    let install = Install::with_core_runtime(true);
    // The launcher refuses a CLI without a core beside it, though this one attaches to a running
    // core and starts none.
    std::fs::copy(
        required_env("EVORCH_ENTRANCE_CORE_EXE"),
        install.bin.join("evorch-core"),
    )
    .unwrap();
    seed_catalog(&install.home.join("cache"));
    let mock = mock(responses);
    let config = install.home.join("uc");
    provider_config(&config, &mock.base_url());
    let project = install.home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    // The project is one the core knows and trusts (the sidebar of the configuration directory).
    let mut sidebar = workspace_state::SidebarState::default();
    sidebar
        .add_project(
            workspace_state::ProjectId::new("project"),
            "entrance",
            &project,
        )
        .unwrap();
    sidebar.projects[0].trust = workspace_state::TrustState::Approved;
    std::fs::write(
        config.join("sidebar.json"),
        serde_json::to_vec(&sidebar).unwrap(),
    )
    .unwrap();
    let core = RunningCore::start(&install, &config, &[(KEY_ENV, "entrance-test-key")]);
    OnlineSetup {
        install,
        _mock: mock,
        core,
        config,
        project,
    }
}

impl OnlineSetup {
    /// What the core said, for a failure message: its stderr and the tail of its log files.
    fn diagnostics(&self) -> String {
        let mut text =
            std::fs::read_to_string(self.core._dir.path().join("core.stderr")).unwrap_or_default();
        text.push_str("\nrequests that reached the mock provider:\n");
        for request in self._mock.recorded_requests() {
            let body = request.body.to_string();
            text.push_str(&format!(
                "{} {} {}\n",
                request.method,
                request.path,
                body.chars().take(500).collect::<String>()
            ));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            .to_string();
        let inspect = self.install.through_cli(&[
            "inspect",
            "--db",
            self.core.database().to_str().unwrap(),
            "events",
            "--around",
            &now,
            "--window-ms",
            "600000",
        ]);
        text.push_str(&String::from_utf8_lossy(&inspect.stdout));
        text.push_str(&String::from_utf8_lossy(&inspect.stderr));
        let shown = String::from_utf8_lossy(&inspect.stdout).into_owned();
        if let Some(start) = shown.find("\"run_id\": \"") {
            let id: String = shown[start + 12..]
                .chars()
                .take_while(|c| *c != '"')
                .collect();
            let run = self.install.through_cli(&[
                "inspect",
                "--db",
                self.core.database().to_str().unwrap(),
                "run",
                &id,
                "--full",
            ]);
            text.push_str(
                &String::from_utf8_lossy(&run.stdout)
                    .chars()
                    .take(4000)
                    .collect::<String>(),
            );
            text.push_str(&String::from_utf8_lossy(&run.stderr));
        }
        let logs = self.install.home.join(".local/state/evorch/logs");
        for entry in std::fs::read_dir(&logs).into_iter().flatten().flatten() {
            let content = std::fs::read_to_string(entry.path()).unwrap_or_default();
            let tail: Vec<&str> = content.lines().rev().take(40).collect();
            text.push_str(&format!(
                "\n--- {} ---\n{}",
                entry.path().display(),
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            ));
        }
        text
    }

    fn run_command(&self, no_wait: bool) -> Command {
        let mut command = self.install.command(&self.install.cli(), None);
        command
            .env(KEY_ENV, "entrance-test-key")
            .args(["run", "--project"])
            .arg(&self.project)
            .args(["--role", "worker", "--prompt", "ask me", "--user-config"])
            .arg(&self.config);
        if no_wait {
            command.arg("--no-wait");
        }
        command
    }
}

fn asks_a_question() -> Vec<ScriptedResponse> {
    vec![call(
        "ask",
        MODEL,
        "ask_user",
        json!({"title":"Which format?","questions":[{"heading":"Format","body":"Which format?","options":["JSON","YAML"],"blocking":true}]}),
    )]
}

// Given: the real CLI and a real core, and a model that asks the user a question / When:
// `evorch run --no-wait` is started / Then: the process ends by itself with exit status 3, having
// asked nothing on the terminal.
#[test]
fn the_real_cli_ends_with_exit_3_when_a_question_is_asked_with_no_wait() {
    let setup = online_setup(asks_a_question());

    let output = setup
        .run_command(true)
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(
        output.status.code(),
        Some(3),
        "{output:?}\n{}",
        setup.diagnostics()
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("> "),
        "no prompt without waiting: {output:?}"
    );
    drop(setup.core);
}

// Given: the real CLI waiting for the answer to a question on its terminal / When: it receives
// SIGINT / Then: it ends with exit status 130.
#[test]
fn the_real_cli_ends_with_exit_130_on_sigint() {
    let setup = online_setup(asks_a_question());
    let mut child = setup
        .run_command(false)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The prompt is on stderr; stdin stays open so that the CLI waits for an answer.
    let stderr = child.stderr.take().unwrap();
    let (lines, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stderr);
        let mut buffer = [0u8; 256];
        while let Ok(n) = std::io::Read::read(&mut reader, &mut buffer) {
            if n == 0 || lines.send(buffer[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut shown = Vec::new();
    while !String::from_utf8_lossy(&shown).contains("Which format?") {
        assert!(
            std::time::Instant::now() < deadline,
            "the CLI never asked the question; stderr: {}",
            String::from_utf8_lossy(&shown)
        );
        match seen.recv_timeout(Duration::from_millis(200)) {
            Ok(bytes) => shown.extend(bytes),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "the CLI ended before it asked: {}",
                    String::from_utf8_lossy(&shown)
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the CLI closed stderr: {}", String::from_utf8_lossy(&shown))
            }
        }
    }

    // SAFETY: a plain kill(2) on the child of this test.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the CLI did not end after SIGINT"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(130), "{status:?}");
    drop(setup.core);
}
