//! Hidden read-only preflight; this is not a user capability or a run catalog.
use core_launcher::handoff_description::{HandoffDescription, SchemaRange};
use workbench_host::bootstrap::BootstrapError;

/// The handoff format the Linux `--describe-handoff` reports. An older core's planned-restart
/// preflight requires [`core_instance::HANDOFF_FORMAT_VERSION`], so it refuses this build before
/// capture or exec. Only the external probe uses it: the in-process description, the clean-stop
/// seal and Update keep the internal value.
#[cfg(target_os = "linux")]
pub const EXTERNAL_PROBE_HANDOFF_FORMAT: u32 = 3;
#[cfg(target_os = "linux")]
const _: () = assert!(
    EXTERNAL_PROBE_HANDOFF_FORMAT != 0
        && EXTERNAL_PROBE_HANDOFF_FORMAT != core_instance::HANDOFF_FORMAT_VERSION
);

/// What the hidden Linux `--describe-handoff` probe prints.
#[cfg(target_os = "linux")]
pub fn describe_for_external_probe(
    build_identity: String,
) -> Result<HandoffDescription, BootstrapError> {
    let mut description = describe_with_verified_identity(build_identity)?;
    description.handoff_format = EXTERNAL_PROBE_HANDOFF_FORMAT;
    Ok(description)
}

pub fn describe() -> Result<HandoffDescription, BootstrapError> {
    describe_with_verified_identity(core_instance::running_build_identity()?)
}

pub fn describe_with_verified_identity(
    build_identity: String,
) -> Result<HandoffDescription, BootstrapError> {
    let schema = storage::supported_schema_versions()?;
    let identity =
        storage::recovery::restart::restart_digest(&runtime::compiled_standard_tool_catalog())?;
    Ok(HandoffDescription::for_running_with_verified_identity(
        build_identity,
        core_instance::HANDOFF_FORMAT_VERSION,
        storage::recovery::restart::RESTART_FORMAT_VERSION,
        crate::restart::SNAPSHOT_FORMAT_VERSION,
        SchemaRange {
            minimum: *schema.start(),
            maximum: *schema.end(),
        },
        workbench_protocol::ProtocolVersion::CURRENT.0,
        format!("standard-tools-v1:{identity}"),
    )?)
}
