#![cfg(all(target_os = "linux", feature = "bootstrap-test-support"))]
//! The planned storage stage composes nothing without a verified handoff.
use workbench_host::bootstrap::{BootstrapOptions, planned::PlannedStorage};

#[tokio::test]
async fn planned_storage_without_proof_cannot_compose_or_run_maintenance() {
    let data = tempfile::tempdir().unwrap();
    let owners = test_socket_dir::SocketDir::new();
    let project = data.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let config = data.path().join("config");
    std::fs::create_dir(&config).unwrap();
    let stage = PlannedStorage::open(BootstrapOptions {
        config_dir: config.clone(),
        ownership_root: owners.path().into(),
        project_root: project,
    })
    .await
    .unwrap();
    assert!(stage.runtime().list_agents().is_empty());
    assert!(!config.join("credentials").exists());
    assert!(!owners.path().join("owners.db").exists());
    assert!(stage.prepare_adopted("unproven").is_err());
    assert!(!owners.path().join("owners.db").exists());
}

#[tokio::test]
async fn planned_storage_lease_contention_does_not_compose_or_fall_back() {
    let data = tempfile::tempdir().unwrap();
    let config = data.path().join("config");
    let project = data.path().join("project");
    let owners = data.path().join("owners");
    std::fs::create_dir(&config).unwrap();
    std::fs::create_dir(&project).unwrap();
    let exclusive = storage::try_exclusive(&config.join("evorch-events.db"), &owners)
        .unwrap()
        .unwrap();
    let options = BootstrapOptions {
        config_dir: config,
        project_root: project,
        ownership_root: owners.clone(),
    };
    assert!(
        PlannedStorage::open_with_lease_wait(options.clone(), std::time::Duration::ZERO)
            .await
            .is_err()
    );
    assert!(!owners.join("owners.db").exists());
    drop(exclusive);
    let stage = PlannedStorage::open_with_lease_wait(options, std::time::Duration::ZERO)
        .await
        .unwrap();
    assert!(stage.runtime().list_agents().is_empty());
    assert!(!owners.join("owners.db").exists());
}
