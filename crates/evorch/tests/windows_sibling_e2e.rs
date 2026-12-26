//! `evorch` starts the `evorch-core.exe` beside it on Windows. A second copy of `evorch.exe`
//! stands in for the core: it refuses the core's arguments and exits before it is ready,
//! which the launcher counts as a crash and reports.
#![cfg(windows)]
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(install: &Path, project: &Path, config: &Path) -> Output {
    Command::new(install.join("evorch.exe"))
        .args(["run", "--role", "worker", "--prompt", "x", "--project"])
        .arg(project)
        .arg("--user-config")
        .arg(config)
        .env_remove("EVORCH_CLI_NO_START")
        .output()
        .expect("run evorch")
}

#[test]
fn the_core_beside_evorch_is_started_only_when_it_is_trusted() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let install = temp.path().join("bin");
    let project = temp.path().join("project");
    fs::create_dir(&install).expect("install directory");
    fs::create_dir(&project).expect("project directory");
    let sibling = install.join("evorch-core.exe");
    let evorch = env!("CARGO_BIN_EXE_evorch");
    fs::copy(evorch, install.join("evorch.exe")).expect("copy evorch");
    fs::copy(evorch, &sibling).expect("copy the sibling");
    let ledger = |config: &Path| config.join(".evorch-core.crash-budget");

    let config = temp.path().join("started");
    let output = run(&install, &project, &config);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("core exited before ready"), "{stderr}");
    let recorded: serde_json::Value =
        serde_json::from_slice(&fs::read(ledger(&config)).expect("a ledger")).expect("JSON");
    assert_eq!(recorded["crashes_ms"].as_array().map(Vec::len), Some(1));

    // Refused while looking for the sibling: nothing is started or counted.
    let refused = |name: &str, why: &str| {
        let config = temp.path().join(name);
        let output = run(&install, &project, &config);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(why), "{stderr}");
        assert!(!stderr.contains("core exited before ready"), "{stderr}");
        assert!(!ledger(&config).exists(), "{name}");
    };
    let status = Command::new("icacls")
        .arg(&sibling)
        .arg("/grant")
        .arg("*S-1-1-0:(W)")
        .status()
        .expect("icacls");
    assert!(status.success(), "icacls: {status}");
    refused("writable", "untrusted executable path");
    fs::remove_file(&sibling).expect("remove the sibling");
    refused("missing", "evorch-core.exe");
}
