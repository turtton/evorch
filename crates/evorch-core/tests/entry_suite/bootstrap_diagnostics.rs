#![cfg(target_os = "linux")]
//! Startup stderr through the real core entry point.

use std::{fs, process::Command};

#[test]
fn bootstrap_error_keeps_a_label_following_an_escape_for_an_ascii_letter() {
    let dir = test_socket_dir::SplitDir::new();
    let exe = dir.path().join("core");
    fs::copy(std::env::var_os("CARGO_BIN_EXE_evorch-core").unwrap(), &exe).unwrap();
    test_support::guard_bundle::bind_copy(&exe, "core").unwrap();
    let suffix = ["gh", "p_", &"C".repeat(36)].concat();
    let label = format!(r"config-\u0041{suffix}");
    let config = dir.path().join(&label);
    fs::create_dir(&config).unwrap();
    fs::write(config.join("config.toml"), "[invalid").unwrap();
    let out = Command::new(exe)
        .args(["--config-dir".as_ref(), config.as_os_str()])
        .env("XDG_STATE_HOME", dir.sockets())
        .env("XDG_RUNTIME_DIR", dir.sockets())
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("evorch-core: failed to parse config") && stderr.contains(&label),
        "startup stderr must report the configuration path without changing the ordinary label"
    );
}
