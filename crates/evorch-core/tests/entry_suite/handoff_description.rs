#![cfg(target_os = "linux")]
#[path = "../../shared-test-support/exec_fixture.rs"]
mod exec_fixture;
use core_launcher::handoff::{
    CurrentElf, HandoffDescription, HandoffTarget, ProbeLimits,
    targets::{RestartTarget, TargetRequirements, TargetSelection},
};
use evorch_core::handoff_description::EXTERNAL_PROBE_HANDOFF_FORMAT;
use std::{process::Command, time::Duration};
#[test]
fn product_description_is_hidden_canonical_and_has_no_bootstrap_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let executable_dir = tempfile::tempdir().unwrap();
    let product = exec_fixture::product_copy(executable_dir.path());
    let output = Command::new(&product)
        .args(["--describe-handoff", "--config-dir"])
        .arg(dir.path().join("absent-config"))
        .env("XDG_STATE_HOME", dir.path().join("absent-state"))
        .env("XDG_RUNTIME_DIR", dir.path().join("absent-runtime"))
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            test_support::absent_user_bus(dir.path().join("absent-runtime")),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let description: HandoffDescription = serde_json::from_slice(&output.stdout).unwrap();
    let range = storage::supported_schema_versions().unwrap();
    assert_eq!(description.handoff_format, EXTERNAL_PROBE_HANDOFF_FORMAT);
    assert_eq!(
        description.restart_format,
        storage::recovery::restart::RESTART_FORMAT_VERSION
    );
    assert_eq!(
        description.snapshot_format,
        evorch_core::restart::SNAPSHOT_FORMAT_VERSION
    );
    assert_eq!(description.schema.minimum, *range.start());
    assert_eq!(description.schema.maximum, *range.end());
    assert_eq!(
        description.protocol,
        workbench_protocol::ProtocolVersion::CURRENT.0
    );
    assert_eq!(
        description.build_identity,
        core_instance::handoff::elf_identity(&product).unwrap()
    );
    let fingerprint =
        storage::recovery::restart::restart_digest(&runtime::compiled_standard_tool_catalog())
            .unwrap();
    assert_eq!(
        description.tool_catalog,
        format!("standard-tools-v1:{fingerprint}")
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "no DB, lock, owner, socket, receipt or config write"
    );
    let help = Command::new(&product).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(!String::from_utf8_lossy(&help.stdout).contains("--describe-handoff"));
}

/// An older core's planned-restart preflight requires the internal handoff format, which this
/// build no longer reports to the external probe: it refuses before capture or exec.
#[tokio::test]
async fn an_older_planned_preflight_refuses_this_build() {
    let executable_dir = tempfile::tempdir().unwrap();
    let product = exec_fixture::product_copy(executable_dir.path());
    let current = CurrentElf::record().unwrap();
    let running = evorch_core::handoff_description::describe().unwrap();
    assert_eq!(
        running.handoff_format,
        core_instance::HANDOFF_FORMAT_VERSION
    );
    let platform = running.platform.clone();
    let preflight = |handoff| {
        RestartTarget::preflight(
            TargetSelection {
                id: "target",
                configured_path: Some(&product),
                timeout: Duration::from_secs(1),
            },
            &current,
            TargetRequirements {
                handoff,
                restart: running.restart_format,
                snapshot: running.snapshot_format,
                storage_schema: running.schema.maximum,
                protocol: running.protocol,
                platform: &platform,
            },
            ProbeLimits::default(),
            std::future::pending(),
        )
    };
    let error = preflight(core_instance::HANDOFF_FORMAT_VERSION)
        .await
        .err()
        .expect("an older preflight accepted this build");
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert_eq!(error.to_string(), "incompatible handoff target");
    assert!(preflight(EXTERNAL_PROBE_HANDOFF_FORMAT).await.is_ok());
}

/// Update reads only the platform and the schema range of the probed description.
#[tokio::test]
async fn the_probe_update_uses_still_accepts_this_build() {
    let executable_dir = tempfile::tempdir().unwrap();
    let product = exec_fixture::product_copy(executable_dir.path());
    let target = HandoffTarget::probe(&product, ProbeLimits::default())
        .await
        .unwrap();
    let running = evorch_core::handoff_description::describe().unwrap();
    let schema = *storage::supported_schema_versions().unwrap().end();
    assert_eq!(target.description().platform, running.platform);
    assert!(target.description().schema.minimum <= schema);
    assert!(target.description().schema.maximum >= schema);
}
