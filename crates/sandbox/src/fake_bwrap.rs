//! A fake bubblewrap that records each run, for tests that must see whether a probe ran.
//!
//! Finding bwrap reads the process's `PATH`, which a test must not change in a shared test
//! process. [`FakeBwrap::run_isolated`] runs one test again in a child process of the same test
//! binary, with the fake first on `PATH`; the child does the check and the parent reads the marker.

use std::path::PathBuf;
use std::process::Command;

const CHILD: &str = "EVORCH_FAKE_BWRAP_CHILD";

pub(crate) struct FakeBwrap {
    dir: tempfile::TempDir,
}

impl FakeBwrap {
    /// A `bwrap` script that appends a line to the marker file and exits 0, so a probe passes.
    pub(crate) fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("fake bwrap directory");
        std::fs::create_dir(dir.path().join("bin")).expect("fake bwrap bin");
        let script = dir.path().join("bin/bwrap");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho ran >> '{}'\nexit 0\n",
                dir.path().join("marker").display()
            ),
        )
        .expect("fake bwrap script");
        // fs::write closes the file before returning, so running it does not hit ETXTBSY.
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("fake bwrap mode");
        Self { dir }
    }

    pub(crate) fn program(&self) -> PathBuf {
        self.dir.path().join("bin/bwrap")
    }

    /// Whether the fake has run.
    pub(crate) fn ran(&self) -> bool {
        self.dir.path().join("marker").exists()
    }

    /// In the parent: run the test named `exact` (its full path) again in a child with the fake
    /// first on `PATH`, require that the child test passed, and return the fake to inspect. In
    /// the child: run `check` and return `None`, so the caller stops there.
    pub(crate) fn run_isolated(exact: &str, check: impl FnOnce()) -> Option<Self> {
        if std::env::var_os(CHILD).is_some() {
            check();
            return None;
        }
        let fake = Self::new();
        let mut path = std::ffi::OsString::from(fake.dir.path().join("bin"));
        if let Some(rest) = std::env::var_os("PATH") {
            path.push(":");
            path.push(rest);
        }
        let output = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", exact, "--nocapture", "--include-ignored"])
            .env(CHILD, "1")
            .env("PATH", path)
            .output()
            .expect("child test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child test did not pass: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Some(fake)
    }
}
