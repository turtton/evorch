#![cfg(target_os = "linux")]
//! The fixture seeds a held child completion; it then drives public restart
//! admission, capture, raw exec, and recovery over the real control and HTTP wires.
#[allow(dead_code)] // Share the fixture driver, not the other cache scenarios.
#[path = "../../tests/planned_exec_cache/mod.rs"]
mod planned_exec_cache;
#[path = "../../shared-test-support/signal_entry.rs"]
mod signal_entry;
#[path = "../../tests/renderer_support/without_artifact_tool.rs"]
mod without_artifact_tool;

use evorch_core::lifecycle::product_exit::{ProductExitContext, ProductOptions};
use planned_exec_cache::{Scenario, check, worker::PublicRestartFixture};
use serde_json::json;
use std::io::Write;

#[tokio::test(flavor = "multi_thread")]
async fn restart_with_unarchived_pending_child_delivers_once_in_successor() {
    check(Scenario::RestartPendingChild {
        missing_binding: false,
    })
    .await;
}

#[tokio::test]
async fn initial_restart_admission_repairs_missing_retained_binding() {
    check(Scenario::RestartPendingChild {
        missing_binding: true,
    })
    .await;
}

#[test]
#[ignore = "private predecessor process; entry constructor masks signals before libtest"]
fn cache_predecessor() {
    planned_exec_cache::worker::run();
}

async fn serve_public_restart_fixture(fixture: PublicRestartFixture) {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .try_init();
    let PublicRestartFixture {
        mut host,
        backend,
        instance,
        mut driver,
        listener,
        signals,
        config_dir,
    } = fixture;
    host.graph_collector()
        .rebuild_after_logical_adoption_for_fixture()
        .unwrap();
    let snapshot = host.graph_collector().snapshot().unwrap();
    assert_eq!(snapshot.count.get(), 0, "{snapshot:?}");
    backend.publish_endpoint(instance.clone()).unwrap();
    let context = ProductExitContext::new(
        instance,
        signal_entry::mask().clone(),
        signals.clone(),
        driver.control_drain(),
        ProductOptions::new(config_dir, false),
    );
    let publication = evorch_core::admin_composition::install(
        &evorch_core::admin_composition::Inputs::new(&host, &backend)
            .with_finalization(driver.finalization(), &context),
    );
    assert_eq!(
        publication,
        evorch_core::admin_composition::capability::Publication::Published
    );
    println!(
        "{}",
        json!({"status":"ready", "socket": listener.local_addr().unwrap().as_pathname().unwrap(),
               "attachments": host.runtime.attachment_root().unwrap().path()})
    );
    std::io::stdout().flush().unwrap();
    driver
        .run_owned_with_web(&mut host, backend, listener, None, signals, &context)
        .await
        .unwrap();
    panic!("fixture exited before adopting the configured product");
}
