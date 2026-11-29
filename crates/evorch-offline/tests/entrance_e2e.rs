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
        }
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
            .env("XDG_RUNTIME_DIR", self.home.join("run"));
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

/// A named pipe: opening it for reading or writing waits for the other side.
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
    // Opening the pipe for writing returns exactly when the tool has opened it for reading:
    // it is past both locks, and blocked until the writer is closed.
    let writer = std::fs::OpenOptions::new().write(true).open(&pipe).unwrap();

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

// (a) of the compatibility notes (docs/single-core-integration.md): an online command under a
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
