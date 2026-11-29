//! Hidden read-only preflight; this is not a user capability or a run catalog.
use core_launcher::handoff::{HandoffDescription, SchemaRange};
use workbench_host::bootstrap::BootstrapError;

pub fn describe() -> Result<HandoffDescription, BootstrapError> {
    let schema = storage::supported_schema_versions()?;
    let identity =
        storage::recovery::restart::restart_digest(&runtime::compiled_standard_tool_catalog())?;
    Ok(HandoffDescription::for_running(
        core_instance::handoff::HANDOFF_FORMAT_VERSION,
        crate::restart::SNAPSHOT_FORMAT_VERSION,
        SchemaRange {
            minimum: *schema.start(),
            maximum: *schema.end(),
        },
        workbench_protocol::ProtocolVersion::CURRENT.0,
        format!("standard-tools-v1:{identity}"),
    )?)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn archived_waiting_recipe_rejects_a_pre_retention_successor() {
        let current = super::describe().unwrap();
        let mut predecessor = current.clone();
        predecessor.snapshot_format = 1;
        let result = predecessor.require(
            current.handoff_format,
            current.snapshot_format,
            current.schema.maximum,
            current.protocol,
            &current.platform,
        );
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
    }
}
