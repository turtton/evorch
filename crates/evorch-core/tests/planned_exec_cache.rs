#![cfg(target_os = "linux")]
//! M2 -> raw exec -> production successor, with an input-derived HTTP cache.
//! The predecessor is a fixture ELF, not the product: both real identities are
//! recorded. Same-build matrix is covered by recovery_activation_cache; actual
//! same-build product -> product exec belongs to Stage 16a-2 F4.
//! The categorized worker case uses a captured wait fixture and two processes
//! driving the real Workspace command; it does not stand in for physical exec.
#[path = "planned_exec_cache/mod.rs"]
mod planned_exec_cache;
#[path = "../shared-test-support/signal_entry.rs"]
mod signal_entry;
#[path = "renderer_support/without_artifact_tool.rs"]
mod without_artifact_tool;

use planned_exec_cache::{Scenario, check};

#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_different_build_unchanged_catalog_preserves_cache_prefix() {
    check(Scenario::SameCatalog).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_different_build_changed_catalog_has_one_tools_only_boundary() {
    check(Scenario::ChangedCatalog).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_changed_builtin_catalog_preserves_disconnected_mcp_prefix() {
    check(Scenario::DisconnectedMcp).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_archived_waiting_changes_only_effective_tools_on_first_unarchived_request() {
    check(Scenario::ArchivedCatalog).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn workspace_unarchive_wakes_the_original_worker_with_unchanged_category_and_cache() {
    check(Scenario::ArchivedChild).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_after_natural_shell_safe_point_resumes_the_same_child_and_parent_wait() {
    planned_exec_cache::natural_graph::check().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_after_forced_non_dispatch_preserves_results_and_cache() {
    planned_exec_cache::natural_graph::check_skipped().await;
}

#[test]
#[ignore = "private predecessor process; entry constructor masks signals before libtest"]
fn cache_predecessor() {
    planned_exec_cache::worker::run();
}
