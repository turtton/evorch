//! Trusted product owners retained from entry; no second lock or signal reader.
use super::{OperatorSignals, control::ControlDrainHandle};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

/// The entry's blocked shutdown signals, kept for the planned exec.
#[cfg(target_os = "linux")]
pub type EntryMask = core_instance::handoff::BlockedShutdownSignals;
/// The entry's blocked shutdown signals, kept for the planned exec.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub type EntryMask = super::signals::BlockedShutdownSignals;

/// The core-instance policy the planned exec checks and passes to the successor.
#[cfg(target_os = "linux")]
pub fn exec_policy(mask: &EntryMask) -> &core_instance::handoff::BlockedShutdownSignals {
    mask
}
/// The core-instance policy the planned exec checks and passes to the successor.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn exec_policy(mask: &EntryMask) -> &core_instance::handoff::BlockedShutdownSignals {
    mask.exec_policy()
}

/// Allowlisted startup options, never copied from raw argv or management DTOs.
pub struct ProductOptions {
    config_dir: PathBuf,
    web: bool,
}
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
    mask: Arc<EntryMask>,
    signals: OperatorSignals,
    control: ControlDrainHandle,
    options: ProductOptions,
    description: OnceLock<core_launcher::handoff_description::HandoffDescription>,
}
impl ProductExitContext {
    pub fn new(
        instance: Arc<core_instance::Instance>,
        mask: Arc<EntryMask>,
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
    pub fn instance(&self) -> &Arc<core_instance::Instance> {
        &self.instance
    }
    pub fn mask(&self) -> &Arc<EntryMask> {
        &self.mask
    }
    pub fn signals(&self) -> &OperatorSignals {
        &self.signals
    }
    pub fn control(&self) -> &ControlDrainHandle {
        &self.control
    }
    pub fn options(&self) -> &ProductOptions {
        &self.options
    }

    pub(crate) fn description(
        &self,
    ) -> Result<
        &core_launcher::handoff_description::HandoffDescription,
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
        let description = self.description().map_err(|error| error.to_string())?;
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
            old_build: description.build_identity.clone(),
            purpose: RestartPurpose::CleanStop,
            handoff_version: description.handoff_format,
            snapshot_version: description.snapshot_format,
            storage_version: description.schema.maximum,
            old_builtin_tool_names: host.runtime.restart_builtin_tool_names(),
            old_compiled_catalog_fingerprint: None,
            new_compiled_catalog_fingerprint: None,
            old_effective_tools_fingerprint: None,
            new_effective_tools_fingerprint: None,
        })
    }
}

#[cfg(test)]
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
