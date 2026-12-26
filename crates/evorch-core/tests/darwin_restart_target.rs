#![cfg(all(target_os = "macos", target_arch = "aarch64"))]
//! ADR 0054 step 5: the aarch64-darwin core describes itself (`--describe-handoff`) and adopts a
//! planned handoff, so a running core accepts a build of this step as its planned-restart target,
//! through the preflight and the check before capture.
use core_launcher::handoff::{
    CurrentElf, ProbeLimits,
    targets::{RestartTarget, TargetRequirements, TargetSelection},
};
use std::{fs, os::unix::fs::PermissionsExt, time::Duration};

#[tokio::test]
async fn this_build_is_accepted_as_a_planned_restart_target() {
    let dir = tempfile::tempdir().unwrap();
    let product = dir.path().join("evorch-core");
    fs::copy(env!("CARGO_BIN_EXE_evorch-core"), &product).unwrap();
    fs::set_permissions(&product, fs::Permissions::from_mode(0o700)).unwrap();
    // What a running core of this build requires of its target.
    let running = evorch_core::handoff_description::describe().unwrap();
    let current = CurrentElf::record().unwrap();
    let checked = RestartTarget::preflight(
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
    .expect("this build was refused at the preflight");
    let checked = checked
        .before_capture(&current, ProbeLimits::default(), std::future::pending())
        .await
        .expect("this build was refused before capture");
    assert_eq!(
        checked.request().description().build_identity,
        core_instance::platform::darwin::image::target_identity(&product).unwrap()
    );
}
