#![cfg(all(target_os = "macos", target_arch = "aarch64"))]
//! A serving core started with a `--launch-fd` that it did not inherit is refused at entry,
//! before the signal observer's kqueue or the pinned image could take that descriptor number
//! and `LaunchGuard::adopt` could take ownership of it (ADR 0054 step 5, #2064 review).
use std::{
    os::unix::process::CommandExt,
    process::{Command, Stdio},
};

#[test]
fn a_serving_core_refuses_a_launch_fd_it_did_not_inherit() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_evorch-core"));
    // Descriptor 3 is closed in the core even when the runner leaks an open one without
    // close-on-exec.
    // SAFETY: only fcntl, which is async-signal-safe, runs between fork and exec.
    unsafe {
        command.pre_exec(|| {
            let flags = libc::fcntl(3, libc::F_GETFD);
            if flags >= 0 && libc::fcntl(3, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command
        .arg("--config-dir")
        .arg(&config)
        .args(["--launch-fd", "3"])
        .env("HOME", dir.path().join("home"))
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stderr:\n{stderr}");
    assert!(
        stderr.contains("--launch-fd 3 is not an open descriptor at entry"),
        "stderr:\n{stderr}"
    );
    assert!(!config.exists());
}
