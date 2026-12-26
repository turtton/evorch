//! `evorch-offline cloud token set` against the built executable: a core holding the config
//! directory refuses it before anything is stored or printed. No case reaches the OS keyring.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

const TOKEN: &str = "sentinel-token-e2e-91af";

#[test]
fn a_running_core_refuses_set_and_nothing_shows_the_token() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let _core = core_instance::MaintenanceGuard::acquire(dir.path()).unwrap();

    let mut child = Command::new(
        std::env::var("CARGO_BIN_EXE_evorch-offline").expect("CARGO_BIN_EXE_evorch-offline"),
    )
    .args(["cloud", "token", "set", "--config-dir"])
    .arg(dir.path())
    .env("RUST_LOG", "trace")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    // The command refuses without reading, so the write may find the pipe closed.
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{TOKEN}\n").as_bytes());
    let output = child.wait_with_output().unwrap();

    assert_eq!(output.status.code(), Some(1));
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(!text.contains(TOKEN), "{text}");
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("core is running"), "{stderr}");
    assert!(!dir.path().join("credentials").exists());
}
