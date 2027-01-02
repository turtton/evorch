//! What the lib tests that need the SDK backend's host services share.

use crate::RunId;
use providers::provider::claude_agent_sdk::{install_host_services, run_copy_dir};
use std::sync::OnceLock;

/// The services of the SDK backend, installed once: its holds are per process, and installing
/// again would drop the holds of a test running beside this one. Another test that installs them
/// again (`compose::tests::run_backend`) is kept apart only by the runner's one process per test
/// (nextest), not by this cell.
pub(crate) fn host_services() {
    static INSTALLED: OnceLock<tempfile::TempDir> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let base = tempfile::tempdir().unwrap();
        install_host_services(sandbox::SpawnLedger::new(), base.path()).unwrap();
        base
    });
}

/// Leaves a session record in the run's directory; [`host_services`] must be installed.
pub(crate) fn record_session(run: RunId) {
    let dir = run_copy_dir(&run.to_string()).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("binding.json"), "{}").unwrap();
}
