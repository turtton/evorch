//! Hidden read-only preflight; this is not a user capability or a run catalog.
use core_launcher::handoff::{HandoffDescription, SchemaRange};
use workbench_host::bootstrap::BootstrapError;

pub fn describe() -> Result<HandoffDescription, BootstrapError> {
    describe_with_verified_identity(core_instance::handoff::running_elf_identity()?)
}

pub fn describe_with_verified_identity(
    build_identity: String,
) -> Result<HandoffDescription, BootstrapError> {
    let schema = storage::supported_schema_versions()?;
    let identity =
        storage::recovery::restart::restart_digest(&runtime::compiled_standard_tool_catalog())?;
    Ok(HandoffDescription::for_running_with_verified_identity(
        build_identity,
        core_instance::handoff::HANDOFF_FORMAT_VERSION,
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
