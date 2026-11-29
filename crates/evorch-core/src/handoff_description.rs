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
    fn combined_snapshot_rejects_each_pre_combination_successor() {
        let current = super::describe().unwrap();
        assert_eq!(current.snapshot_format, 4);
        // 2 was archive-only and 3 was interruption-only; neither represents both.
        for older in [1, 2, 3] {
            let mut target = current.clone();
            target.snapshot_format = older;
            let result = target.require(
                current.handoff_format,
                current.snapshot_format,
                current.schema.maximum,
                current.protocol,
                &current.platform,
            );
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
        }
    }
}
