//! `evorch-core federation rotate-instance` (ADR 0050): the offline step that follows restoring
//! this core's database from a backup. It takes the launch guard and the instance lock a serving core takes, so it
//! cannot run while a core serves and no request can reach the restored state before the new
//! instance id is committed.
use crate::instance::{ConfigIdentity, Instance, InstanceError, LaunchGuard};
use std::path::Path;

/// Commit a new federation instance id into the database of `config_dir`.
pub fn rotate_instance(
    config_dir: &Path,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let identity = ConfigIdentity::new(config_dir)?;
    let running = |error: InstanceError| -> Box<dyn std::error::Error + Send + Sync> {
        match error {
            InstanceError::AlreadyRunning => {
                "a core is running for this configuration directory; stop it before rotating".into()
            }
            other => other.into(),
        }
    };
    let launch: LaunchGuard = LaunchGuard::acquire(&identity).map_err(running)?;
    // The launch guard only orders launches; the instance lock is what a serving core holds.
    let _instance = Instance::acquire_default(&launch).map_err(running)?;
    let db = storage::Database::open(&storage::StorageConfig {
        db_path: identity.config_dir().join("evorch-events.db"),
        ..Default::default()
    })?;
    Ok(storage::federation::rotate_instance(&db)?)
}
