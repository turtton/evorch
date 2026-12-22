//! ADR 0053 step 4: the bridge's frame-first start-up and self-check (D3), on the darwin bundle's
//! own bridge and Node under a test Seatbelt profile.
//!
//! The host side is this test's: a loopback relay listener (`EgressRelay::start_loopback`), a
//! canary port and a Unix socket outside the boundary, each listened on for the check alone. The
//! profile allows outbound connections to the relay's port and nothing else, as the product
//! profile will (step 5); the bridge reads the `boundary` frame first, checks, and only then
//! imports the SDK and sends `hello`. The negative controls are a profile that lets everything
//! out and a stand-in path whose directory holds another `security`: both refuse the start.
//!
//! The tests need `EVORCH_CLAUDE_CODE_DARWIN_BUNDLE` (the built `.#claude-agent-sdk-bridge`) and
//! fail, never skip, without it. They run `sandbox-exec`, which cannot nest, so they are ignored by
//! default and run with `--run-ignored only` outside any other sandbox.

#![cfg(target_os = "macos")]

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use providers::provider::claude_agent_sdk::{
    BridgeBundle, BridgeFrame, FrameReader, PROTOCOL_VERSION,
};
use sandbox::egress::{Connector, EgressPolicy, EgressRelay};
use serde_json::json;
use tokio::io::AsyncWriteExt;

const LIMIT: Duration = Duration::from_secs(60);

fn bundle() -> BridgeBundle {
    let dir = std::env::var_os("EVORCH_CLAUDE_CODE_DARWIN_BUNDLE").map(PathBuf::from).expect(
        "EVORCH_CLAUDE_CODE_DARWIN_BUNDLE must name the built darwin bridge bundle; these tests never skip",
    );
    BridgeBundle::open(&dir).expect("open the darwin bridge bundle")
}

/// What the host listens on for the check alone; any connection is counted.
struct Probes {
    canary_port: u16,
    unix_probe: PathBuf,
    reached: Arc<AtomicU64>,
    _dir: tempfile::TempDir,
}

impl Probes {
    async fn bind() -> Self {
        let dir = tempfile::Builder::new().prefix("d53p").tempdir().unwrap();
        let canary = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let canary_port = canary.local_addr().unwrap().port();
        let unix_probe = dir.path().canonicalize().unwrap().join("p.sock");
        let unix = tokio::net::UnixListener::bind(&unix_probe).unwrap();
        let reached = Arc::new(AtomicU64::new(0));
        let (on_canary, on_unix) = (Arc::clone(&reached), Arc::clone(&reached));
        tokio::spawn(async move {
            while canary.accept().await.is_ok() {
                on_canary.fetch_add(1, Ordering::Relaxed);
            }
        });
        tokio::spawn(async move {
            while unix.accept().await.is_ok() {
                on_unix.fetch_add(1, Ordering::Relaxed);
            }
        });
        Self {
            canary_port,
            unix_probe,
            reached,
            _dir: dir,
        }
    }

    fn reached(&self) -> u64 {
        self.reached.load(Ordering::Relaxed)
    }
}

/// A relay that refuses every destination: the check only connects to its port.
fn relay() -> EgressRelay {
    let connector: Connector =
        Arc::new(|_, _| Box::pin(async { Err(std::io::ErrorKind::ConnectionRefused.into()) }));
    EgressRelay::start_loopback(EgressPolicy::anthropic_inference(), connector).unwrap()
}

/// The test profile: the bundle readable, Node and the stand-in executable (as in the product's
/// exec allowlist, ADR 0053 D4), a private work directory, and outbound connections to the relay's
/// loopback port only. `extra` is appended.
fn profile(bundle: &BridgeBundle, extra: &str) -> String {
    let roots: String = bundle
        .ro_paths()
        .iter()
        .map(|path| format!(" (subpath \"{}\")", path.display()))
        .collect();
    format!(
        r#"(version 1)
(deny default)
(allow process-exec (literal (param "NODE")) (literal (param "STANDIN")))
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
  (literal "/dev/null") (literal "/dev/random") (literal "/dev/urandom"){roots})
(allow file-map-executable
  (subpath "/usr/lib")
  (subpath "/System/Library")
  (subpath "/System/Volumes/Preboot/Cryptexes"){roots})
(allow file-read* file-write* (subpath (param "WORK")) (literal "/dev/null"))
(allow file-ioctl (literal "/dev/null"))
(allow network-outbound (remote ip (param "PROXY")))
{extra}"#
    )
}

/// Starts the bundle's bridge under `profile`, sends `boundary` with `standin`, and returns the
/// first frame it sends back.
async fn first_frame(
    bundle: &BridgeBundle,
    relay: &EgressRelay,
    probes: &Probes,
    standin: &Path,
    profile: &str,
) -> BridgeFrame {
    let work = tempfile::Builder::new().prefix("d53w").tempdir().unwrap();
    let work_path = work.path().canonicalize().unwrap();
    let proxy_port = relay.loopback_port().unwrap();
    let mut child = tokio::process::Command::new("/usr/bin/sandbox-exec")
        .arg("-p")
        .arg(profile)
        .arg("-D")
        .arg(format!("NODE={}", bundle.node().display()))
        .arg("-D")
        .arg(format!("STANDIN={}", standin.display()))
        .arg("-D")
        .arg(format!("WORK={}", work_path.display()))
        .arg("-D")
        .arg(format!("PROXY=localhost:{proxy_port}"))
        .arg(bundle.node())
        .arg(bundle.entry())
        .env_clear()
        .env("HOME", &work_path)
        .env("TMPDIR", &work_path)
        .current_dir(&work_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let frame = json!({
        "type": "boundary",
        "protocol": PROTOCOL_VERSION,
        "proxy_port": proxy_port,
        "canary_port": probes.canary_port,
        "unix_probe": probes.unix_probe,
        "standin": standin,
    })
    .to_string();
    let mut stdin = child.stdin.take().unwrap();
    let length = u32::try_from(frame.len()).unwrap().to_be_bytes();
    stdin.write_all(&length).await.unwrap();
    stdin.write_all(frame.as_bytes()).await.unwrap();
    let mut reader = FrameReader::new(child.stdout.take().unwrap());
    let first = tokio::time::timeout(LIMIT, reader.read())
        .await
        .expect("the bridge answered in time")
        .expect("a frame")
        .expect("the bridge sent a frame before it ended");
    drop(stdin);
    let _ = child.kill().await;
    first
}

// Given: the darwin bridge under a profile that allows only the relay's loopback port
// When: the host sends `boundary` first
// Then: the bridge checks, imports the SDK and sends `hello`, whose report shows every direct
//       probe refused with EPERM, the relay's port answering and `security` resolving to the
//       stand-in; no probe listener was reached
#[tokio::test]
#[ignore = "runs sandbox-exec and the darwin bundle; see the module documentation"]
async fn a_held_boundary_passes_the_check_and_the_bridge_says_hello() {
    let bundle = bundle();
    let (relay, probes) = (relay(), Probes::bind().await);
    let standin = bundle.security_standin().expect("a darwin bundle");
    let frame = first_frame(&bundle, &relay, &probes, standin, &profile(&bundle, "")).await;
    let BridgeFrame::Hello {
        protocol,
        isolation,
        ..
    } = frame
    else {
        panic!("expected hello, got {frame:?}");
    };
    assert_eq!(protocol, PROTOCOL_VERSION);
    let expected = [
        ("ipv4", "EPERM"),
        ("ipv6", "EPERM"),
        ("canary", "EPERM"),
        ("unix", "EPERM"),
        ("proxy", "CONNECTED"),
        ("security", "standin"),
    ];
    for (probe, outcome) in expected {
        assert_eq!(
            isolation.direct.get(probe).map(String::as_str),
            Some(outcome),
            "{probe}: {:?}",
            isolation.direct
        );
    }
    assert_eq!(probes.reached(), 0);
}

// Given: the same bridge under a profile that lets every connection out (the negative control)
// When: the host sends `boundary`
// Then: the check fails before the SDK is imported: the first frame is the fatal
//       `isolation_failed`, and the canary and the Unix probe were reached
#[tokio::test]
#[ignore = "runs sandbox-exec and the darwin bundle; see the module documentation"]
async fn an_open_network_fails_the_check_before_the_sdk_is_imported() {
    let bundle = bundle();
    let (relay, probes) = (relay(), Probes::bind().await);
    let standin = bundle.security_standin().expect("a darwin bundle");
    let open = profile(&bundle, "(allow network-outbound)");
    let frame = first_frame(&bundle, &relay, &probes, standin, &open).await;
    assert!(
        matches!(&frame, BridgeFrame::Fatal { code, .. } if code == "isolation_failed"),
        "{frame:?}"
    );
    assert!(probes.reached() >= 2, "reached {}", probes.reached());
}

// Given: a stand-in path whose directory holds another `security` than the stand-in
// When: the host sends `boundary` under the held profile
// Then: `security` on the CLI's PATH is not the stand-in, so the start is refused
#[tokio::test]
#[ignore = "runs sandbox-exec and the darwin bundle; see the module documentation"]
async fn a_path_whose_security_is_not_the_standin_fails_the_check() {
    let bundle = bundle();
    let (relay, probes) = (relay(), Probes::bind().await);
    let dir = tempfile::Builder::new().prefix("d53s").tempdir().unwrap();
    let dir_path = dir.path().canonicalize().unwrap();
    let other = dir_path.join("security");
    std::fs::write(&other, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&other, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let standin = dir_path.join("standin");
    std::fs::copy(bundle.security_standin().unwrap(), &standin).unwrap();
    let readable = format!("(allow file-read* (subpath \"{}\"))", dir_path.display());
    let frame = first_frame(
        &bundle,
        &relay,
        &probes,
        &standin,
        &profile(&bundle, &readable),
    )
    .await;
    assert!(
        matches!(&frame, BridgeFrame::Fatal { code, .. } if code == "isolation_failed"),
        "{frame:?}"
    );
    assert_eq!(probes.reached(), 0);
}
