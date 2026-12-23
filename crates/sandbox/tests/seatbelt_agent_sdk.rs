//! The product profile of the Claude Agent SDK child (ADR 0053 D3, D4) run through
//! `/usr/bin/sandbox-exec` with the darwin bundle's own Node. Each forbidden operation runs next
//! to the same operation on an allowed target, so a refusal cannot come from a missing fixture.
//!
//! Ignored by default: `sandbox-exec` cannot nest, and the bundle comes from
//! `EVORCH_CLAUDE_CODE_DARWIN_BUNDLE`. The macOS CI job builds the bundle and runs them.
#![cfg(target_os = "macos")]

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sandbox::seatbelt::{AgentSdkBoundary, SeatbeltProfile};
use tempfile::TempDir;

const PROBE: &str = r#"
const fs = require("node:fs");
const net = require("node:net");
const { spawnSync } = require("node:child_process");
const [op, target, extra] = process.argv.slice(1);
const done = (outcome) => { process.stdout.write(outcome); process.exit(0); };
const fail = (error) => done("denied:" + (error.code || error.message));
try {
  if (op === "write") { fs.writeFileSync(target, "x"); done("ok"); }
  if (op === "require") { require(target); done("ok"); }
  if (op === "read") { fs.readFileSync(target); done("ok"); }
  if (op === "list") { fs.readdirSync(target); done("ok"); }
  if (op === "rename") { fs.renameSync(target, extra); done("ok"); }
  if (op === "exec") {
    const run = spawnSync(target, [extra || "--version"], { stdio: "ignore" });
    if (run.error) fail(run.error); else done("exit:" + run.status);
  }
  if (op === "listen") {
    const server = net.createServer();
    server.on("error", fail);
    server.listen(0, "127.0.0.1", () => { server.close(); done("ok"); });
  }
  if (op === "tcp" || op === "unix") {
    const socket = op === "tcp"
      ? net.connect({ host: "127.0.0.1", port: Number(target) })
      : net.connect({ path: target });
    socket.on("connect", () => { socket.destroy(); done("ok"); });
    socket.on("error", fail);
  }
} catch (error) { fail(error); }
"#;

struct Bundle {
    root: PathBuf,
    node: PathBuf,
    cli: PathBuf,
    standin: PathBuf,
    ro_paths: Vec<PathBuf>,
}

fn bundle() -> Bundle {
    let root = PathBuf::from(
        std::env::var_os("EVORCH_CLAUDE_CODE_DARWIN_BUNDLE")
            .expect("EVORCH_CLAUDE_CODE_DARWIN_BUNDLE names the darwin bridge bundle"),
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("bundle.json")).unwrap()).unwrap();
    let path = |key: &str| PathBuf::from(manifest[key].as_str().unwrap());
    Bundle {
        node: path("node"),
        cli: path("cli"),
        standin: path("security_standin"),
        ro_paths: manifest["ro_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| PathBuf::from(value.as_str().unwrap()))
            .collect(),
        root,
    }
}

struct Launch {
    _dir: TempDir,
    root: PathBuf,
    work: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    store: PathBuf,
    outside: PathBuf,
    proxy: TcpListener,
    bundle: Bundle,
}

impl Launch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let [work, home, tmp, store, outside] =
            ["work", "home", "tmp", "store", "outside"].map(|name| root.join(name));
        for path in [&work, &home, &tmp, &store, &outside] {
            fs::create_dir(path).unwrap();
        }
        fs::write(store.join("item"), b"stored").unwrap();
        fs::write(outside.join("f"), b"outside").unwrap();
        Self {
            _dir: dir,
            root,
            work,
            home,
            tmp,
            store,
            outside,
            proxy: TcpListener::bind("127.0.0.1:0").unwrap(),
            bundle: bundle(),
        }
    }

    fn boundary(&self, loopback_listener: bool) -> AgentSdkBoundary {
        let mut runtime = vec![self.bundle.root.clone()];
        runtime.extend(self.bundle.ro_paths.iter().cloned());
        AgentSdkBoundary {
            executables: vec![
                self.bundle.node.clone(),
                self.bundle.cli.clone(),
                self.bundle.standin.clone(),
            ],
            runtime,
            read_files: vec![self.work.clone()],
            writable: vec![self.home.clone(), self.tmp.clone()],
            store: Some(self.store.clone()),
            proxy_port: self.proxy.local_addr().unwrap().port(),
            loopback_listener,
        }
    }

    fn run(&self, loopback_listener: bool, args: &[&str]) -> String {
        let profile =
            SeatbeltProfile::compile_agent_sdk(&self.boundary(loopback_listener)).unwrap();
        let output = Command::new("/usr/bin/sandbox-exec")
            .args(profile.sandbox_exec_args())
            .arg(&self.bundle.node)
            .arg("-e")
            .arg(PROBE)
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("TMPDIR", &self.tmp)
            .current_dir(&self.work)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success() && !stdout.is_empty(),
            "{args:?}: {} {stdout} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    }

    fn inference(&self, args: &[&str]) -> String {
        self.run(false, args)
    }
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn assert_denied(outcome: &str, what: &str) {
    assert!(outcome.starts_with("denied:"), "{what}: {outcome}");
}

// Given: the product profile of an inference launch
// When: the bundle's Node loads `os`, reads the system ICU data, and writes, reads and renames
//       inside and outside its directories
// Then: `os` loads and the ICU data is readable, the shared working directory can be listed but
//       not written, HOME, TMPDIR and the store's contents are writable, a directory moves
//       within HOME but the store itself cannot be moved there, and nothing outside them can be
//       read or written
#[test]
#[ignore = "runs sandbox-exec, which cannot nest, on the darwin bundle; the macOS CI job runs it"]
fn the_child_writes_only_its_own_directories_and_the_stores_contents() {
    let launch = Launch::new();

    assert_eq!(launch.inference(&["require", "os"]), "ok");
    let icu = fs::read_dir("/usr/share/icu")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "dat"))
        .expect("the system ICU data");
    assert_eq!(launch.inference(&["read", path(&icu)]), "ok");

    assert_eq!(launch.inference(&["list", path(&launch.work)]), "ok");
    assert_denied(
        &launch.inference(&["write", path(&launch.work.join("a"))]),
        "writing the shared working directory",
    );
    assert_eq!(fs::read_dir(&launch.work).unwrap().count(), 0);
    for dir in [&launch.home, &launch.tmp] {
        assert_eq!(launch.inference(&["write", path(&dir.join("a"))]), "ok");
    }
    assert_eq!(
        launch.inference(&["write", path(&launch.store.join("item"))]),
        "ok"
    );
    assert_eq!(
        launch.inference(&[
            "rename",
            path(&launch.store.join("item")),
            path(&launch.store.join("moved")),
        ]),
        "ok"
    );
    // The control: a directory moves within HOME on the same volume, so the store's refusal
    // below comes from the rule on the store itself, not from where it would go.
    fs::create_dir(launch.home.join("movable")).unwrap();
    assert_eq!(
        launch.inference(&[
            "rename",
            path(&launch.home.join("movable")),
            path(&launch.home.join("moved")),
        ]),
        "ok"
    );
    assert_denied(
        &launch.inference(&[
            "rename",
            path(&launch.store),
            path(&launch.home.join("gone")),
        ]),
        "renaming the store",
    );
    assert!(launch.store.is_dir());
    assert_denied(
        &launch.inference(&["write", path(&launch.outside.join("g"))]),
        "writing outside",
    );
    assert_denied(
        &launch.inference(&["read", path(&launch.outside.join("f"))]),
        "reading outside",
    );
    assert_denied(
        &launch.inference(&["read", "/etc/hosts"]),
        "reading /etc/hosts",
    );
}

// Given: the product profile of an inference launch with a relay port and another loopback
//       listener and a Unix socket on the host
// When: the bundle's Node connects to each and tries to listen
// Then: only the relay port is reached; a sign-in launch may also listen on loopback
#[test]
#[ignore = "runs sandbox-exec, which cannot nest, on the darwin bundle; the macOS CI job runs it"]
fn the_child_reaches_only_the_relay_port() {
    let launch = Launch::new();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let socket = launch.outside.join("s");
    let _unix = UnixListener::bind(&socket).unwrap();
    let relay = launch.proxy.local_addr().unwrap().port().to_string();
    let other_port = other.local_addr().unwrap().port().to_string();

    assert_eq!(launch.inference(&["tcp", &relay]), "ok");
    assert_denied(
        &launch.inference(&["tcp", &other_port]),
        "another loopback port",
    );
    assert_denied(
        &launch.inference(&["unix", path(&socket)]),
        "a host Unix socket",
    );
    assert_denied(&launch.inference(&["listen"]), "listening during inference");
    assert_eq!(launch.run(true, &["listen"]), "ok");
    assert_denied(
        &launch.run(true, &["tcp", &other_port]),
        "another port at sign-in",
    );
}

// Given: the product profile of an inference launch
// When: the bundle's Node starts the allowlisted CLI and `security` stand-in, and others
// Then: the allowlist starts, and system executables and a script it wrote are refused
#[test]
#[ignore = "runs sandbox-exec, which cannot nest, on the darwin bundle; the macOS CI job runs it"]
fn the_child_executes_only_the_allowlist() {
    let launch = Launch::new();
    let script = launch.work.join("run.sh");
    fs::write(&script, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        launch.inference(&[
            "exec",
            path(&launch.bundle.standin),
            "find-generic-password"
        ]),
        "exit:44"
    );
    assert_eq!(
        launch.inference(&["exec", path(&launch.bundle.cli), "--version"]),
        "exit:0"
    );
    assert_denied(&launch.inference(&["exec", "/bin/echo"]), "/bin/echo");
    assert_denied(
        &launch.inference(&["exec", "/usr/bin/security"]),
        "the real security",
    );
    assert_denied(
        &launch.inference(&["exec", path(&script)]),
        "a script it wrote",
    );
}
