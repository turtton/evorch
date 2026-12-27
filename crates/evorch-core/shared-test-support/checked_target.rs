//! Real capture-checked target fixture shared by finalizer and lifecycle tests: an ELF on
//! Linux, a thin arm64 Mach-O on aarch64-darwin.
use core_launcher::handoff::{
    CurrentElf, HandoffDescription, ProbeLimits, SchemaRange,
    targets::{CaptureCheckedTarget, RestartTarget, TargetRequirements, TargetSelection},
};
use std::{os::unix::fs::PermissionsExt, path::Path, sync::Arc};
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
pub async fn checked_target(dir: &Path) -> (Arc<CurrentElf>, CaptureCheckedTarget) {
    // This child only describes a real ELF. The call count independently proves
    // that stage 6 does NOT reprobe/spawn after the final spawn fence.
    static CURRENT: std::sync::OnceLock<Arc<CurrentElf>> = std::sync::OnceLock::new();
    let current = CURRENT
        .get_or_init(|| Arc::new(CurrentElf::record().unwrap()))
        .clone();
    // Use a small image rather than repeatedly hashing this large debug test
    // binary. Neither this describing wrapper nor that image is ever execed.
    let elf = dir.join("described-elf");
    let build_identity = described_image(&elf);
    std::fs::set_permissions(&elf, std::fs::Permissions::from_mode(0o700)).unwrap();
    let d = HandoffDescription {
        version: 2,
        build_identity,
        elf_path: elf,
        handoff_format: core_instance::HANDOFF_FORMAT_VERSION,
        restart_format: storage::recovery::restart::RESTART_FORMAT_VERSION,
        snapshot_format: crate::restart::SNAPSHOT_FORMAT_VERSION,
        schema: SchemaRange {
            minimum: 1,
            maximum: 1000,
        },
        protocol: 1,
        platform: core_launcher::handoff_description::running_platform(),
        tool_catalog: "fixture-catalog".into(),
    };
    let path = dir.join("target");
    let calls = dir.join("probes");
    let json = serde_json::to_string(&d).unwrap().replace('\'', "'\\''");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf 'probe\\n' >> {}\nprintf '%s\\n' '{}'\n",
            quote(&calls),
            json,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let checked = RestartTarget::preflight(
        TargetSelection {
            id: "target",
            configured_path: Some(&path),
            timeout: std::time::Duration::from_secs(300),
        },
        &current,
        TargetRequirements {
            handoff: core_instance::HANDOFF_FORMAT_VERSION,
            restart: storage::recovery::restart::RESTART_FORMAT_VERSION,
            snapshot: crate::restart::SNAPSHOT_FORMAT_VERSION,
            storage_schema: 62,
            protocol: 1,
            platform: &d.platform,
        },
        ProbeLimits::default(),
        std::future::pending(),
    )
    .await
    .unwrap()
    .before_capture(&current, ProbeLimits::default(), std::future::pending())
    .await
    .unwrap();
    (current, checked)
}

/// A small real ELF, and its identity.
#[cfg(target_os = "linux")]
fn described_image(path: &Path) -> String {
    std::fs::copy("/bin/sh", path).unwrap();
    core_instance::handoff::elf_identity(path).unwrap()
}
/// A thin arm64 Mach-O header and a body: the target check reads only the header and hashes the
/// file (system binaries such as `/bin/sh` are universal, which a target may not be).
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn described_image(path: &Path) -> String {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const CPU_TYPE_ARM64: u32 = 0x0100_000c;
    let mut image = Vec::new();
    image.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
    image.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
    image.extend_from_slice(b"described fixture image");
    std::fs::write(path, image).unwrap();
    core_instance::platform::darwin::image::target_identity(path).unwrap()
}
