#![cfg(target_os = "linux")]
//! Retained and retired waits restored through the logical planned fixture, with an
//! input-derived HTTP cache. A parent waits on a child and is archived; a second
//! process restores it and drives the real Workspace, Send, Continue and Stop
//! commands. It does not stand in for physical exec.
#[path = "planned_exec_cache/mod.rs"]
mod planned_exec_cache;
#[path = "../shared-test-support/signal_entry.rs"]
mod signal_entry;

use planned_exec_cache::{Scenario, check};

#[tokio::test(flavor = "multi_thread")]
async fn workspace_unarchive_wakes_the_original_worker_with_unchanged_category_and_cache() {
    check(Scenario::ArchivedChild).await;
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

#[test]
#[ignore = "private predecessor process; entry constructor masks signals before libtest"]
fn cache_predecessor() {
    planned_exec_cache::worker::run();
}
