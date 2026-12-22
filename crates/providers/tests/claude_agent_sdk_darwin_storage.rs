//! ADR 0053 step 1: the storage gate (D2) for the pinned Claude Code on macOS.
//!
//! The pinned darwin CLI runs directly under a test Seatbelt profile that keeps every Keychain
//! closed (no exec of `/usr/bin/security`, no Mach service), with the evorch `security` stand-in
//! as the only `security` on its `PATH`. Its traffic goes through a CONNECT proxy in this test to
//! the loopback TLS stand-in of the official hosts (`claude_agent_sdk_bridge/mock.rs`). No real
//! account, no real service: every credential is made when the test runs.
//!
//! This is not the product launch (that is step 5): the profile here is only as narrow as the gate
//! needs, which is that the Keychain cannot be reached.
//!
//! The tests need `EVORCH_CLAUDE_CODE_DARWIN_CLI` (the `claude` binary of the pinned
//! `@anthropic-ai/claude-agent-sdk-darwin-arm64`, checked against its SHA-256 below) and fail,
//! never skip, without it. They run `sandbox-exec`, which cannot nest, so they are ignored by
//! default and run with `--run-ignored only` outside any other sandbox.

#![cfg(target_os = "macos")]

#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/profile.rs"]
mod profile;

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use mock::Mock;
use profile::Profile;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

/// The SHA-256 of the pinned CLI (Claude Code 2.1.329, `claude-agent-sdk-darwin-arm64` 0.3.329).
const PINNED_CLI_SHA256: &str = "8c1729568b19cdadedd0a978bf692f9f279ef554c8a333c4e132b94fd8725550";
/// Each CLI run must end within this; a hang fails the test instead of the job.
const RUN_LIMIT: Duration = Duration::from_secs(120);

fn cli() -> PathBuf {
    let path = std::env::var_os("EVORCH_CLAUDE_CODE_DARWIN_CLI").map(PathBuf::from).expect(
        "EVORCH_CLAUDE_CODE_DARWIN_CLI must name the pinned darwin `claude` (see GATE.md, ADR 0053 step 1); these tests never skip",
    );
    let bytes = std::fs::read(&path).expect("read the pinned CLI");
    let digest = format!("{:x}", Sha256::digest(&bytes));
    assert_eq!(
        digest,
        PINNED_CLI_SHA256,
        "{} is not the pinned CLI",
        path.display()
    );
    path.canonicalize().unwrap()
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap()
}

/// Builds the stand-in from its source into `<dir>/security`.
fn build_standin(dir: &Path) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../sidecars/claude-agent-sdk/security-standin/security.c");
    let out = dir.join("security");
    let status = std::process::Command::new("/usr/bin/cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-o"])
        .arg(&out)
        .arg(&source)
        .status()
        .expect("run cc");
    assert!(status.success(), "the stand-in did not build");
    canonical(&out)
}

/// A CONNECT proxy on loopback that tunnels the two official hosts to the stand-in and refuses
/// every other destination. It records every destination asked for.
struct Proxy {
    port: u16,
    asked: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Proxy {
    async fn start(upstream: std::net::SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let _ = tunnel(client, upstream, seen).await;
                });
            }
        });
        Self { port, asked, task }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

async fn tunnel(
    mut client: TcpStream,
    upstream: std::net::SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if client.read(&mut byte).await? == 0 || head.len() > 8192 {
            return Ok(());
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let target = head
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("CONNECT "))
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or("")
        .to_owned();
    seen.lock().unwrap().push(target.clone());
    if target != "api.anthropic.com:443" && target != "platform.claude.com:443" {
        client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await?;
        return Ok(());
    }
    let mut server = TcpStream::connect(upstream).await?;
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    tokio::io::copy_bidirectional(&mut client, &mut server).await?;
    Ok(())
}

/// The test profile. It denies by default and opens only what the CLI needs to run; in
/// particular no `process-exec` of `/usr/bin/security` and no `mach-lookup` at all, so no Keychain
/// can be reached whatever the CLI tries.
const TEST_PROFILE: &str = r#"(version 1)
(deny default)
(allow process-fork)
(allow process-exec (literal (param "CLI")) (literal (param "STANDIN")))
(allow signal (target same-sandbox))
(allow process-info* (target same-sandbox))
(allow sysctl-read)
(allow file-read-metadata)
(allow file-read*
  (literal "/")
  (subpath "/usr/lib")
  (subpath "/usr/share")
  (subpath "/System/Library")
  (subpath "/System/Volumes/Preboot/Cryptexes")
  (subpath "/private/var/db/timezone")
  (literal "/private/etc/localtime")
  (literal "/dev/null") (literal "/dev/zero") (literal "/dev/random") (literal "/dev/urandom")
  (literal (param "CLI"))
  (literal (param "STANDIN"))
  (literal (param "CA")))
(allow file-map-executable
  (subpath "/usr/lib")
  (subpath "/System/Library")
  (subpath "/System/Volumes/Preboot/Cryptexes")
  (literal (param "CLI"))
  (literal (param "STANDIN")))
(allow file-read* file-write*
  (subpath (param "STORE"))
  (subpath (param "CONFIG"))
  (subpath (param "HOME"))
  (subpath (param "WORK"))
  (literal "/dev/null"))
(allow file-ioctl (literal "/dev/null"))
(allow network-outbound (remote ip (param "PROXY")))
(allow network-bind (local ip "localhost:*"))
(allow network-inbound (local ip "localhost:*"))
"#;

/// The diagnostic variant of (d): the same profile, but executing `/usr/bin/security` and reading
/// one keychain file are allowed, so that only the Mach rule stands between it and the item.
const SECURITY_ALLOWED: &str = r#"
(allow process-exec (literal "/usr/bin/security"))
(allow file-read* file-map-executable (literal "/usr/bin/security"))
(allow file-read* file-write* (subpath (param "KEYCHAIN_DIR")))
"#;

/// The directories of one launch.
struct Launch {
    _root: tempfile::TempDir,
    cli: PathBuf,
    path_dir: PathBuf,
    standin: PathBuf,
    store: PathBuf,
    config: PathBuf,
    home: PathBuf,
    work: PathBuf,
    ca: PathBuf,
    proxy: Proxy,
}

impl Launch {
    /// `with_standin: false` is the negative control (e): the CLI's `PATH` names an empty
    /// directory, so no `security` can be found.
    async fn new(mock: &Mock, store: Option<&Path>, with_standin: bool) -> Self {
        let root = tempfile::Builder::new().prefix("d53").tempdir().unwrap();
        let base = canonical(root.path());
        let make = |name: &str| {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            profile::private(&dir, 0o700);
            dir
        };
        let standin_dir = make("bin");
        let standin = build_standin(&standin_dir);
        let empty_bin = make("empty-bin");
        let store = match store {
            Some(store) => canonical(store),
            None => make("store"),
        };
        let ca = base.join("ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        Self {
            cli: cli(),
            path_dir: if with_standin { standin_dir } else { empty_bin },
            standin,
            store,
            config: make("config"),
            home: make("home"),
            work: make("work"),
            ca,
            proxy: Proxy::start(mock.addr).await,
            _root: root,
        }
    }

    fn command(
        &self,
        program: &Path,
        args: &[&str],
        extra_profile: &str,
        extra: &[(&str, &Path)],
    ) -> tokio::process::Command {
        let mut command = tokio::process::Command::new("/usr/bin/sandbox-exec");
        command
            .arg("-p")
            .arg(format!("{TEST_PROFILE}{extra_profile}"));
        let proxy = format!("localhost:{}", self.proxy.port);
        let params: Vec<(&str, &Path)> = vec![
            ("CLI", &self.cli),
            ("STANDIN", &self.standin),
            ("CA", &self.ca),
            ("STORE", &self.store),
            ("CONFIG", &self.config),
            ("HOME", &self.home),
            ("WORK", &self.work),
        ];
        for (name, value) in params.iter().chain(extra.iter()) {
            command.arg("-D").arg(format!("{name}={}", value.display()));
        }
        command.arg("-D").arg(format!("PROXY={proxy}"));
        command.arg(program).args(args);
        let proxy_url = format!("http://127.0.0.1:{}", self.proxy.port);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("TMPDIR", &self.work)
            .env("CLAUDE_CODE_TMPDIR", &self.work)
            .env("PATH", &self.path_dir)
            .env("CLAUDE_CONFIG_DIR", &self.config)
            .env("CLAUDE_SECURESTORAGE_CONFIG_DIR", &self.store)
            .env("LANG", "C.UTF-8")
            .env("HTTPS_PROXY", &proxy_url)
            .env("https_proxy", &proxy_url)
            .env("NO_PROXY", "")
            .env("DISABLE_AUTOUPDATER", "1")
            .env("DISABLE_TELEMETRY", "1")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("NODE_EXTRA_CA_CERTS", &self.ca)
            .current_dir(&self.work)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// One print-mode turn, as a session that has to present a valid credential does.
    async fn turn(&self) -> std::process::Output {
        let child = self
            .command(&self.cli, &["-p", "hello", "--model", "sonnet"], "", &[])
            .spawn()
            .unwrap();
        tokio::time::timeout(RUN_LIMIT, child.wait_with_output())
            .await
            .expect("the CLI turn hung")
            .unwrap()
    }

    fn credentials(&self) -> Option<Value> {
        std::fs::read(self.store.join(".credentials.json"))
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
    }

    fn store_names(&self) -> Vec<String> {
        names(&self.store)
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn refresh_token(credentials: &Value) -> &str {
    credentials["claudeAiOauth"]["refreshToken"]
        .as_str()
        .unwrap_or("")
}

/// Marks the stored access token expired without changing the tokens, so the next turn refreshes.
fn expire(store: &Path) {
    let file = store.join(".credentials.json");
    let mut credentials: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    credentials["claudeAiOauth"]["expiresAt"] = json!(1_000);
    std::fs::write(&file, credentials.to_string()).unwrap();
    profile::private(&file, 0o600);
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// An expired synthetic profile that the stand-in serves, in its own store directory.
fn expired_profile(mock: &Mock) -> (tempfile::TempDir, Profile) {
    let root = tempfile::Builder::new().prefix("d53p").tempdir().unwrap();
    let profile = Profile::create(&canonical(root.path()), "max", true);
    profile.serve(mock);
    (root, profile)
}

// Given: an empty store and the stand-in of the two official hosts, the Keychain closed
// When: the pinned CLI's own `auth login --claudeai` runs and the code of the page is pasted
// Then: the credential is in `store/.credentials.json` and the store holds nothing else (a)
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs sandbox-exec and the pinned darwin CLI; see the module documentation"]
async fn a_sign_in_writes_only_the_file_store() {
    let mock = Mock::start().await;
    let root = tempfile::Builder::new().prefix("d53p").tempdir().unwrap();
    let profile = Profile::create(&canonical(root.path()), "max", false);
    std::fs::remove_file(profile.dir.join(".credentials.json")).unwrap();
    let code = profile::unique("synthetic-code");
    mock.enable_oauth("not-issued-yet", "not-issued-yet");
    mock.grant_code(&code, &profile.access, &profile.refresh);
    mock.oauth_profile(profile.service_profile(json!(false)));
    let launch = Launch::new(&mock, Some(&profile.dir), true).await;

    let mut child = launch
        .command(&launch.cli, &["auth", "login", "--claudeai"], "", &[])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let stderr = child.stderr.take().unwrap();
    let errors = tokio::spawn(async move {
        let mut text = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut text).await;
        text
    });
    let url = tokio::time::timeout(RUN_LIMIT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(start) = line.find("https://claude.com/cai/oauth/authorize?") {
                return Some(line[start..].split_whitespace().next().unwrap().to_owned());
            }
        }
        None
    })
    .await
    .expect("no authorization URL in time");
    let Some(url) = url else {
        panic!(
            "the CLI ended without an authorization URL: {}",
            errors.await.unwrap()
        );
    };
    let state = url
        .split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("state="))
        .unwrap()
        .to_owned();
    stdin
        .write_all(format!("{code}#{state}\n").as_bytes())
        .await
        .unwrap();
    let drain = tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    let status = tokio::time::timeout(RUN_LIMIT, child.wait())
        .await
        .expect("the login hung")
        .unwrap();
    drain.await.unwrap();
    assert!(status.success(), "login failed: {}", errors.await.unwrap());
    assert_eq!(launch.store_names(), [".credentials.json"]);
    let stored = launch.credentials().unwrap();
    assert_eq!(refresh_token(&stored), profile.refresh);
    let mode = std::fs::metadata(launch.store.join(".credentials.json")).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode.permissions()) & 0o777,
        0o600
    );
    let size = mode.len();
    println!(
        "(a) credential file: {size} bytes; destinations: {:?}",
        launch.proxy.asked()
    );
    assert!(
        launch
            .proxy
            .asked()
            .iter()
            .all(|host| host == "api.anthropic.com:443" || host == "platform.claude.com:443")
    );
}

// Given: an expired credential in the store, the Keychain closed, the stand-in on PATH
// When: a turn runs, then the access token expires again and a second turn runs
// Then: each turn refreshes once, the rotated token is in the file, and the second refresh sends
//       the rotated refresh token, never the old one (b)
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs sandbox-exec and the pinned darwin CLI; see the module documentation"]
async fn a_refresh_lands_in_the_file_and_the_next_session_uses_the_rotated_token() {
    let mock = Mock::start().await;
    let (_root, profile) = expired_profile(&mock);
    let launch = Launch::new(&mock, Some(&profile.dir), true).await;

    let first = launch.turn().await;
    assert!(
        first.status.success(),
        "first turn: {}",
        text(&first.stderr)
    );
    assert_eq!(mock.refresh_posts(), 1);
    let rotated = launch.credentials().unwrap();
    let stats = mock.oauth_stats();
    assert_ne!(refresh_token(&rotated), profile.refresh);
    assert_eq!(refresh_token(&rotated), stats.refresh);

    expire(&launch.store);
    let second = launch.turn().await;
    assert!(
        second.status.success(),
        "second turn: {}",
        text(&second.stderr)
    );
    assert_eq!(mock.refresh_posts(), 2);
    let stats = mock.oauth_stats();
    assert_eq!(
        stats.refused_refresh_tokens, 0,
        "an old refresh token was sent"
    );
    assert_eq!(refresh_token(&launch.credentials().unwrap()), stats.refresh);
    let size = std::fs::metadata(launch.store.join(".credentials.json"))
        .unwrap()
        .len();
    println!(
        "(b) refreshes: {}; credential file: {size} bytes; store: {:?}",
        mock.refresh_posts(),
        launch.store_names()
    );
    assert_eq!(launch.store_names(), [".credentials.json"]);
}

// Given: an expired credential whose refresh token the service refuses (`invalid_grant`)
// When: a turn runs
// Then: the turn fails and the CLI clears the refresh token in the file (c)
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs sandbox-exec and the pinned darwin CLI; see the module documentation"]
async fn an_invalid_grant_clears_the_token_in_the_file() {
    let mock = Mock::start().await;
    let (_root, profile) = expired_profile(&mock);
    mock.oauth_refuse_all();
    let launch = Launch::new(&mock, Some(&profile.dir), true).await;

    let turn = launch.turn().await;
    assert!(!turn.status.success());
    assert!(mock.refresh_posts() >= 1);
    let stored = launch.credentials().unwrap();
    assert_eq!(
        refresh_token(&stored),
        "",
        "the dead refresh token was not cleared: {stored}"
    );
}

/// A keychain file created by the test, deleted again when dropped.
struct Keychain(PathBuf);

impl Drop for Keychain {
    fn drop(&mut self) {
        let _ = std::process::Command::new("/usr/bin/security")
            .arg("delete-keychain")
            .arg(&self.0)
            .output();
    }
}

// Given: the test profile, and a keychain file with an item that the host can read
// When: a sandboxed command executes `/usr/bin/security`, and, in a variant that allows that exec
//       and the keychain file, reads the item
// Then: the exec is refused, and the variant cannot read the item because no Mach service of the
//       Security subsystem is allowed; the host reads it (the positive control) (d)
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs sandbox-exec and the pinned darwin CLI; see the module documentation"]
async fn the_profile_keeps_the_keychain_closed_on_its_own() {
    let mock = Mock::start().await;
    let launch = Launch::new(&mock, None, true).await;
    let dir = tempfile::Builder::new().prefix("d53k").tempdir().unwrap();
    let dir_path = canonical(dir.path());
    let keychain = Keychain(dir_path.join("probe.keychain"));
    let path = keychain.0.to_str().unwrap();
    let host = |args: &[&str]| {
        std::process::Command::new("/usr/bin/security")
            .args(args)
            .output()
            .unwrap()
    };
    assert!(
        host(&["create-keychain", "-p", "pw", path])
            .status
            .success()
    );
    let secret = profile::unique("keychain-probe");
    assert!(
        host(&[
            "add-generic-password",
            "-s",
            "evorch-d53",
            "-a",
            "probe",
            "-w",
            &secret,
            path
        ])
        .status
        .success()
    );
    assert!(
        host(&["unlock-keychain", "-p", "pw", path])
            .status
            .success()
    );
    let control = host(&["find-generic-password", "-s", "evorch-d53", "-w", path]);
    assert_eq!(text(&control.stdout).trim(), secret, "positive control");

    let security = Path::new("/usr/bin/security");
    let find = ["find-generic-password", "-s", "evorch-d53", "-w", path];
    let refused = launch
        .command(security, &find, "", &[])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success());
    assert!(!text(&refused.stdout).contains(&secret));

    let variant = launch
        .command(
            security,
            &find,
            SECURITY_ALLOWED,
            &[("KEYCHAIN_DIR", &dir_path)],
        )
        .output()
        .await
        .unwrap();
    assert!(
        !variant.status.success(),
        "the item was read: {}",
        text(&variant.stderr)
    );
    assert!(!text(&variant.stdout).contains(&secret));
    println!(
        "(d) exec refused: {}; variant: {}",
        text(&refused.stderr).trim(),
        text(&variant.stderr).trim()
    );
}

// Given: an expired credential and no `security` on the CLI's PATH (the negative control)
// When: a turn runs
// Then: the CLI cannot read its store strictly (the spawn of `security` fails), so it does not
//       refresh at all, the turn fails on the expired token and the file is unchanged: this is
//       why the stand-in exists (e)
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs sandbox-exec and the pinned darwin CLI; see the module documentation"]
async fn without_the_standin_the_cli_does_not_refresh() {
    let mock = Mock::start().await;
    let (_root, profile) = expired_profile(&mock);
    let before = profile.credentials();
    let launch = Launch::new(&mock, Some(&profile.dir), false).await;

    let turn = launch.turn().await;
    println!(
        "(e) turn ok: {}; refresh requests: {}; output: {}",
        turn.status.success(),
        mock.refresh_posts(),
        text(&turn.stdout).trim()
    );
    assert!(!turn.status.success());
    assert_eq!(
        mock.refresh_posts(),
        0,
        "the CLI refreshed without the stand-in: re-check ADR 0053 D2"
    );
    assert_eq!(launch.credentials().unwrap(), before);
}
