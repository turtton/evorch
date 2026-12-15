//! The core's `tracing` output reaches its log file, but only the targets that
//! explain a connection: a crate that logs what it was given (an external
//! checker's stderr, which can hold credentials) never reaches the file. This
//! file holds one test: the subscriber is process-wide.

use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};

#[tokio::test(flavor = "multi_thread")]
async fn the_core_saves_connection_diagnostics_and_nothing_a_tool_logged() {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("evorch").join("logs");
    evorch_core::logging::init_in(Some(logs.clone()));
    evorch_core::logging::start();

    tracing::warn!(
        target: "evorch_core::connection_log",
        conn = 7,
        kind = "BrokenPipe",
        "connection task ended with an I/O error"
    );
    tracing::warn!(
        target: "tools::post_edit",
        stderr = "token=sk-live-0123456789",
        "external checker failed"
    );
    tracing::error!(target: "providers::wire", "Authorization: Bearer sk-live-0123456789");
    tracing::info!(
        target: "thread_retention::tool_bodies",
        outcome = "retry",
        reason = "AdmissionChanged",
        attempt = 2,
        "tool body tick"
    );
    tracing::info!(
        target: "thread_retention::online",
        thread = "thread-held",
        reason = "ClosureMemberBudget",
        budget = true,
        "online retention candidate held"
    );
    tracing::info!(
        target: "thread_retention::online",
        thread = "thread-over",
        stage = "prepare",
        reason = "TaskBudget",
        table = "tasks",
        key = "parent_run_id",
        limit = 0_u64,
        used = 1_u64,
        "online retention budget exceeded"
    );
    tracing::debug!(target: "thread_retention::online", note = "sk-live-online-debug", "quiet");
    tracing::info!(target: "thread_retention", holds = "sk-live-0123456789", "auto archive tick");
    tracing::error!(target: "thread_retention", error = "sk-live-0123456789", "retention failed");

    // The reasons a client loses its stream: a WARN of each of three modules is
    // saved, their lower levels are not, and neither is anything else in the
    // crates they belong to.
    tracing::warn!(
        target: "workbench_host::subscriptions",
        queued_events = 9,
        "subscription ended: the subscriber did not keep up"
    );
    tracing::info!(target: "workbench_host::subscriptions", note = "sk-live-info-sub", "quiet");
    tracing::warn!(
        target: "event_bus::bus",
        skipped = 31,
        "event subscriber lagged; dropped events"
    );
    tracing::info!(target: "event_bus::bus", note = "sk-live-info-bus", "quiet");
    tracing::warn!(
        target: "evorch_core::backend::endpoint",
        kind = ?std::io::ErrorKind::PermissionDenied,
        "endpoint record republish failed"
    );
    tracing::info!(target: "evorch_core::backend::endpoint", note = "sk-live-info-endpoint", "quiet");
    tracing::warn!(target: "workbench_host::commands", note = "sk-live-host-commands", "other module");
    tracing::info!(target: "event_bus::other", note = "sk-live-bus-other", "other module");

    // A real projection: its epoch change is logged by the code under test, not
    // by this test.
    let root = dir.path().canonicalize().unwrap();
    let mut boot = BootstrappedHost::open(BootstrapOptions {
        config_dir: root.clone(),
        project_root: root.clone(),
        ownership_root: root.join("threads"),
    })
    .await
    .unwrap();
    let projection = boot.host.lock().unwrap().projection().clone();
    let before = projection.instance_epoch().get();
    projection.invalidate();
    let after = projection.instance_epoch().get();
    assert_eq!(after, before + 1);
    boot.shutdown().await.unwrap();
    evorch_core::logging::flush_unbounded();

    let path = logs.join(format!("core-{}.log", std::process::id()));
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("evorch-core logging started"), "{text}");
    assert!(
        text.contains("connection task ended with an I/O error")
            && text.contains("conn=7")
            && text.contains("BrokenPipe"),
        "{text}"
    );
    assert!(
        text.contains("tool body tick")
            && text.contains("outcome=\"retry\"")
            && text.contains("reason=\"AdmissionChanged\"")
            && text.contains("attempt=2"),
        "{text}"
    );
    assert!(
        text.contains("online retention candidate held")
            && text.contains("thread=\"thread-held\"")
            && text.contains("reason=\"ClosureMemberBudget\"")
            && text.contains("budget=true")
            && !text.contains("sk-live-online-debug"),
        "{text}"
    );
    let over = text
        .lines()
        .find(|line| line.contains("online retention budget exceeded"))
        .unwrap_or_else(|| panic!("no budget line: {text}"));
    for expected in [
        "thread=\"thread-over\"",
        "stage=\"prepare\"",
        "reason=\"TaskBudget\"",
        "table=\"tasks\"",
        "key=\"parent_run_id\"",
        "limit=0",
        "used=1",
    ] {
        assert!(over.contains(expected), "{expected}: {over}");
    }
    assert!(
        !text.contains("auto archive tick") && !text.contains("retention failed"),
        "{text}"
    );
    assert!(text.contains("queued_events=9"), "{text}");
    assert!(text.contains("skipped=31"), "{text}");
    assert!(
        text.contains("kind=PermissionDenied") && text.contains("republish failed"),
        "{text}"
    );
    let epoch_line = text
        .lines()
        .find(|line| line.contains("event=\"epoch_changed\""))
        .unwrap_or_else(|| panic!("no epoch change line: {text}"));
    for expected in [
        "reason=\"Explicit\"".to_owned(),
        format!("previous_epoch={before}"),
        format!("epoch={after}"),
        "subscribers=0".to_owned(),
        "dropped=0".to_owned(),
        "error_code=none".to_owned(),
    ] {
        assert!(epoch_line.contains(&expected), "{expected}: {epoch_line}");
    }
    assert_eq!(
        text.lines()
            .filter(|line| line.contains("event=\"epoch_changed\""))
            .count(),
        1,
        "one line per epoch change: {text}"
    );
    assert!(
        !text.contains("sk-live") && !text.contains("external checker failed"),
        "{text}"
    );
    assert!(
        !text.contains("other module") && !text.contains("quiet"),
        "{text}"
    );
}
