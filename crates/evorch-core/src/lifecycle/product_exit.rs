//! Trusted product owners retained from entry; no second lock or signal reader.
#[cfg(target_os = "linux")]
use super::{OperatorSignals, control::ControlDrainHandle};
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// Allowlisted startup options, never copied from raw argv or management DTOs.
#[cfg(target_os = "linux")]
pub struct ProductOptions {
    config_dir: PathBuf,
    web: bool,
}
#[cfg(target_os = "linux")]
impl ProductOptions {
    /// config_dir is the canonical directory obtained from ConfigIdentity.
    pub fn new(config_dir: PathBuf, web: bool) -> Self {
        Self { config_dir, web }
    }
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }
    pub fn successor_args(&self) -> Vec<OsString> {
        let mut args = vec![
            "--config-dir".into(),
            self.config_dir.clone().into_os_string(),
            "--foreground".into(),
        ];
        if self.web {
            args.push("--web".into());
        }
        args
    }
}

/// The SAME entry instance, mask, signal reader and lifecycle drain owner.
/// Construction/getters are memory-only. The finalization leaf builds an
/// environment from these references only when the owned loop accepts a command.
pub struct ProductExitContext {
    instance: Arc<core_instance::Instance>,
    #[cfg(target_os = "linux")]
    mask: Arc<core_instance::handoff::BlockedShutdownSignals>,
    #[cfg(target_os = "linux")]
    signals: OperatorSignals,
    #[cfg(target_os = "linux")]
    control: ControlDrainHandle,
    #[cfg(target_os = "linux")]
    options: ProductOptions,
    #[cfg(target_os = "linux")]
    description: OnceLock<core_launcher::handoff::HandoffDescription>,
}
impl ProductExitContext {
    #[cfg(windows)]
    pub fn new(instance: Arc<core_instance::Instance>) -> Self {
        Self { instance }
    }

    #[cfg(target_os = "linux")]
    pub fn new(
        instance: Arc<core_instance::Instance>,
        mask: Arc<core_instance::handoff::BlockedShutdownSignals>,
        signals: OperatorSignals,
        control: ControlDrainHandle,
        options: ProductOptions,
    ) -> Self {
        Self {
            instance,
            mask,
            signals,
            control,
            options,
            description: OnceLock::new(),
        }
    }
    #[cfg(target_os = "linux")]
    pub fn instance(&self) -> &Arc<core_instance::Instance> {
        &self.instance
    }
    #[cfg(target_os = "linux")]
    pub fn mask(&self) -> &Arc<core_instance::handoff::BlockedShutdownSignals> {
        &self.mask
    }
    #[cfg(target_os = "linux")]
    pub fn signals(&self) -> &OperatorSignals {
        &self.signals
    }
    #[cfg(target_os = "linux")]
    pub fn control(&self) -> &ControlDrainHandle {
        &self.control
    }
    #[cfg(target_os = "linux")]
    pub fn options(&self) -> &ProductOptions {
        &self.options
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn description(
        &self,
    ) -> Result<
        &core_launcher::handoff::HandoffDescription,
        workbench_host::bootstrap::BootstrapError,
    > {
        if let Some(description) = self.description.get() {
            return Ok(description);
        }
        let description = crate::handoff_description::describe()?;
        Ok(self.description.get_or_init(|| description))
    }

    pub(super) fn clean_metadata(
        &self,
        host: &workbench_host::bootstrap::BootstrappedHost,
    ) -> Result<storage::recovery::restart::RestartMetadata, String> {
        use storage::recovery::restart::{RestartMetadata, RestartPurpose};
        #[cfg(target_os = "linux")]
        let (old_build, handoff_version, snapshot_version, storage_version) = {
            let d = self.description().map_err(|error| error.to_string())?;
            (
                d.build_identity.clone(),
                d.handoff_format,
                d.snapshot_format,
                d.schema.maximum,
            )
        };
        #[cfg(windows)]
        let (old_build, handoff_version, snapshot_version, storage_version) = (
            core_instance::running_build_identity().map_err(|error| error.to_string())?,
            core_instance::HANDOFF_FORMAT_VERSION,
            crate::restart::SNAPSHOT_FORMAT_VERSION,
            *storage::supported_schema_versions()
                .map_err(|error| error.to_string())?
                .end(),
        );
        let epoch = host
            .host
            .lock()
            .unwrap()
            .projection()
            .instance_epoch()
            .get();
        Ok(RestartMetadata {
            restart_id: format!("clean-stop-{}", uuid::Uuid::new_v4()),
            capture_id: uuid::Uuid::new_v4().to_string(),
            config_identity: self.instance.identity.clone(),
            old_epoch: epoch,
            old_build,
            purpose: RestartPurpose::CleanStop,
            handoff_version,
            snapshot_version,
            storage_version,
            old_builtin_tool_names: host.runtime.restart_builtin_tool_names(),
            old_compiled_catalog_fingerprint: None,
            new_compiled_catalog_fingerprint: None,
            old_effective_tools_fingerprint: None,
            new_effective_tools_fingerprint: None,
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[test]
    fn successor_argv_is_allowlisted_and_preserves_os_path_and_web_override() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(OsString::from_vec(b"/canonical/config \xff".to_vec()));
        for web in [false, true] {
            let options = ProductOptions::new(path.clone(), web);
            let mut expected: Vec<OsString> = vec![
                "--config-dir".into(),
                path.clone().into_os_string(),
                "--foreground".into(),
            ];
            if web {
                expected.push("--web".into());
            }
            assert_eq!(options.successor_args(), expected);
        }
    }
}
