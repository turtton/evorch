use super::*;

#[tokio::test]
async fn stop_boundary_does_not_keep_a_released_lifecycle_owner_alive() {
    let (_dir, mut host) = boot().await;
    // Deliberately do not install a strong host-side handler in this fixture.
    let core = RestartCoordinator::from_parts(
        host.runtime.clone(),
        HostRestartGate::default(),
        host.restart_producers(),
        host.restart_preparing_services(),
    );
    let weak = Arc::downgrade(&core.0);
    drop(core);
    assert!(
        weak.upgrade().is_none(),
        "runtime must not own the coordinator"
    );
    assert!(matches!(
        host.runtime.stop(RunId::new(u64::MAX), StopScope::SelfOnly),
        Err(RuntimeError::RestartBusy)
    ));
    host.shutdown().await.unwrap();
}
