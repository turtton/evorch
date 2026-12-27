#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
//! M2 -> raw exec -> production successor, with an input-derived HTTP cache.
//! The predecessor is a fixture ELF, not the product: both real identities are
//! recorded. Same-build matrix is covered by recovery_activation_cache; actual
//! same-build product -> product exec belongs to Stage 16a-2 F4.
//! The categorized worker case uses a captured wait fixture and two processes
//! driving the real Workspace command; it does not stand in for physical exec.
#[allow(dead_code)]
#[path = "../shared-test-support/exec_fixture.rs"]
mod exec_fixture;
#[allow(dead_code)]
#[path = "../shared-test-support/exec_process.rs"]
mod exec_process;
#[path = "planned_exec_cache/mod.rs"]
mod planned_exec_cache;
#[path = "../shared-test-support/signal_entry.rs"]
mod signal_entry;
#[path = "renderer_support/without_artifact_tool.rs"]
mod without_artifact_tool;

use planned_exec_cache::{Scenario, check};

#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_adding_hidden_setup_tool_is_not_a_tools_only_boundary() {
    check(Scenario::BeforeSetupCatalog).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_different_build_unchanged_catalog_preserves_cache_prefix() {
    check(Scenario::SameCatalog).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_different_build_changed_catalog_has_one_tools_only_boundary() {
    check(Scenario::ChangedCatalog).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_adding_the_reminder_tools_has_one_tools_only_boundary() {
    check(Scenario::ReminderToolsCatalog).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_teaching_the_reminder_tools_recurrence_has_one_tools_only_boundary() {
    check(Scenario::ReminderRecurrenceCatalog).await;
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
async fn retired_idle_waiting_records_a_single_tools_only_cache_boundary() {
    check(Scenario::RetiredIdleCatalog).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn workspace_unarchive_wakes_the_original_worker_with_unchanged_category_and_cache() {
    check(Scenario::ArchivedChild).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_after_natural_shell_safe_point_resumes_the_same_child_and_parent_wait() {
    planned_exec_cache::natural_graph::check().await;
}

#[tokio::test]
async fn restored_pending_follow_ups_withdraw_or_deliver_once_in_order_after_raw_exec() {
    planned_exec_cache::natural_graph::check_follow_ups().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn raw_exec_after_forced_non_dispatch_preserves_results_and_cache() {
    planned_exec_cache::natural_graph::check_skipped().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_send_or_continue_delivers_retained_wait_once() {
    check(Scenario::ExplicitRetained {
        send: true,
        missing_binding: false,
    })
    .await;
    check(Scenario::ExplicitRetained {
        send: false,
        missing_binding: false,
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn retained_ack_does_not_block_other_host_work_and_automatic_continue_cannot_repair() {
    check(Scenario::RetainedWakeCompetition).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_retained_binding_repairs_only_on_authorized_entry() {
    check(Scenario::ExplicitRetained {
        send: false,
        missing_binding: true,
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn retained_send_rejects_invalid_fork_seed_without_adopting_input() {
    check(Scenario::ExplicitRetained {
        send: true,
        missing_binding: true,
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn retired_waiting_matches_normal_stopped_history_on_explicit_resume() {
    check(Scenario::Retired {
        unarchive: true,
        send: true,
    })
    .await;
    check(Scenario::Retired {
        unarchive: true,
        send: false,
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn retired_waiting_allows_attachment_free_explicit_resume_while_archived() {
    check(Scenario::Retired {
        unarchive: false,
        send: true,
    })
    .await;
    check(Scenario::Retired {
        unarchive: false,
        send: false,
    })
    .await;
}

async fn serve_public_restart_fixture(_: planned_exec_cache::worker::PublicRestartFixture) {
    unreachable!("this suite does not install public restart management")
}

#[test]
#[ignore = "private predecessor process; entry constructor masks signals before libtest"]
fn cache_predecessor() {
    planned_exec_cache::worker::run();
}
