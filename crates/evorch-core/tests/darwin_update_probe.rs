#![cfg(all(target_os = "macos", target_arch = "aarch64"))]
//! ADR 0054 step 6: the aarch64-darwin product describes itself through `--describe-handoff`,
//! so the Update leaf's probe of a built core reads its platform and schema range. The darwin
//! core installs no planned-restart leaf, so nothing takes a planned target from it.
use core_launcher::handoff::{HandoffTarget, ProbeLimits};
use std::{fs, os::unix::fs::PermissionsExt};

#[tokio::test]
async fn the_update_probe_reads_this_builds_platform_and_schema_range() {
    let dir = tempfile::tempdir().unwrap();
    let product = fs::canonicalize(dir.path()).unwrap().join("evorch-core");
    fs::copy(env!("CARGO_BIN_EXE_evorch-core"), &product).unwrap();
    fs::set_permissions(&product, fs::Permissions::from_mode(0o700)).unwrap();
    let running = evorch_core::handoff_description::describe().unwrap();
    let target = HandoffTarget::probe(&product, ProbeLimits::default())
        .await
        .expect("the Update probe refused this build");
    let described = target.description();
    assert_eq!(described.platform, running.platform);
    assert_eq!(described.platform, "darwin-aarch64");
    assert_eq!(described.schema, running.schema);
    assert_eq!(described.elf_path, product);
}
