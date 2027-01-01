//! The sealed core, not a test substitute, retains the existing exclusion layers.
#![cfg(target_os = "linux")]
#[path = "../shared-test-support/product_exec.rs"]
mod product_exec;
use product_exec::{
    artifact::ProductArtifact,
    env::IsolatedEnv,
    launch::{KEY_ENV, ProductLaunch},
    wire::MockProvider,
};
use std::{os::unix::fs::symlink, path::Path};

fn rejected(
    artifact: &ProductArtifact,
    env: &IsolatedEnv,
    config: &Path,
    code: i32,
    reason: Option<&str>,
) {
    let mut other = ProductLaunch::new(artifact, env)
        .args(["--config-dir".as_ref(), config.as_os_str()])
        .start()
        .unwrap();
    let ready = other.process.wait_for_event(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .filter(|value| value["status"] == "ready")
    });
    assert!(ready.is_err(), "a competing core became ready: {ready:?}");
    let report = other.process.join();
    assert_eq!(report.status.unwrap().code(), Some(code), "{report:?}");
    assert!(
        report.orphans.is_empty() && report.unjoined_readers == 0 && !report.reaper_lost,
        "{report:?}"
    );
    if let Some(reason) = reason {
        assert!(report.stderr.contains(reason), "{report:?}");
    }
}
fn stop(mut product: product_exec::launch::ProductProcess<'_>) {
    assert!(product.process.signal(rustix::process::Signal::TERM));
    assert!(product.process.wait_for_event::<()>(|_| None).is_err());
    let report = product.process.join();
    assert!(
        report.success() && report.orphans.is_empty() && report.unjoined_readers == 0,
        "{report:?}"
    );
}
#[test]
fn a_symlink_config_alias_cannot_start_a_second_core() {
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    let mock = MockProvider::scripted(vec![]);
    env.write_product_config(&mock.base_url(), KEY_ENV);
    let mut first = ProductLaunch::new(&artifact, &env).start().unwrap();
    first.wait_ready_event().unwrap();
    let alias = env.root().join("alias");
    symlink(env.config_dir(), &alias).unwrap();
    rejected(&artifact, &env, &alias, 2, None);
    stop(first);
}
#[test]
fn different_configs_cannot_write_the_same_database() {
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    let mock = MockProvider::scripted(vec![]);
    env.write_product_config(&mock.base_url(), KEY_ENV);
    let mut first = ProductLaunch::new(&artifact, &env).start().unwrap();
    first.wait_ready_event().unwrap();
    let second_config = env.root().join("other-config");
    std::fs::create_dir(&second_config).unwrap();
    std::fs::copy(
        env.config_dir().join("config.toml"),
        second_config.join("config.toml"),
    )
    .unwrap();
    symlink(
        env.config_dir().join("evorch-events.db"),
        second_config.join("evorch-events.db"),
    )
    .unwrap();
    rejected(
        &artifact,
        &env,
        &second_config,
        1,
        Some("DB writer lease unavailable"),
    );
    stop(first);
}
#[test]
fn offline_apply_refuses_the_database_of_a_ready_core() {
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    let mock = MockProvider::scripted(vec![]);
    env.write_product_config(&mock.base_url(), KEY_ENV);
    let mut first = ProductLaunch::new(&artifact, &env).start().unwrap();
    first.wait_ready_event().unwrap();
    let error = storage::maintenance::strip_task_progress_cursor(
        &env.config_dir().join("evorch-events.db"),
        &storage::maintenance::StripOptions {
            apply: true,
            no_backup: true,
            no_vacuum: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("database is in use"), "{error}");
    stop(first);
}
#[test]
#[ignore = "role: the reaper of one supervised family (product_exec::reaper)"]
fn f4p_family_reaper() {
    product_exec::reaper::run();
}
