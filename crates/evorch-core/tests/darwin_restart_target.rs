#![cfg(all(target_os = "macos", target_arch = "aarch64"))]
//! ADR 0054 step 4: the aarch64-darwin core has the probe and the targets, but its own
//! `--describe-handoff` answers no description until step 5 lets it adopt a handoff, so no core
//! can choose a build of this step as a planned-restart target. The refusal comes at the target's
//! preflight, before anything is captured.
use core_launcher::handoff::{
    CurrentElf, ProbeLimits,
    targets::{RestartTarget, TargetRequirements, TargetSelection},
};
use std::{fs, os::unix::fs::PermissionsExt, time::Duration};

#[tokio::test]
async fn this_build_is_refused_as_a_planned_restart_target_before_capture() {
    let dir = tempfile::tempdir().unwrap();
    let product = dir.path().join("evorch-core");
    fs::copy(env!("CARGO_BIN_EXE_evorch-core"), &product).unwrap();
    fs::set_permissions(&product, fs::Permissions::from_mode(0o700)).unwrap();
    // What a running core of this build requires of its target.
    let running = evorch_core::handoff_description::describe().unwrap();
    let current = CurrentElf::record().unwrap();
    let error = RestartTarget::preflight(
        TargetSelection {
            id: "next",
            configured_path: Some(&product),
            timeout: Duration::from_secs(60),
        },
        &current,
        TargetRequirements {
            handoff: running.handoff_format,
            restart: running.restart_format,
            snapshot: running.snapshot_format,
            storage_schema: running.schema.maximum,
            protocol: running.protocol,
            platform: &running.platform,
        },
        ProbeLimits::default(),
        std::future::pending(),
    )
    .await
    .err()
    .expect("a build of this step was accepted as a restart target");
    // The product refuses the flag itself and exits 1 without a description; a launch failure
    // of the supervisor (125 to 128) is another status.
    assert_eq!(error.to_string(), "self-description supervisor status 1");
}
