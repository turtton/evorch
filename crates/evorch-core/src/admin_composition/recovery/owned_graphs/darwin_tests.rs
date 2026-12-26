//! ADR 0054 owner decision 5 on aarch64-darwin: the production composition publishes
//! management with the status-only restart leaf and the clean-stop ingress, so a graph is
//! released and resumed and a stop is accepted, while the planned restart stays refused.
use super::*;
use workbench_protocol::namespaces::lifecycle::restart::{
    RequestCleanStop, RequestRestart, RestartBinding, RestartCommand, RestartQuery, RestartReply,
    RestartRequest,
};

fn restart_query(request_id: &str, query: RestartQuery) -> RequestEnvelope {
    envelope(
        request_id,
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::Restart(query))),
    )
}
fn restart_command(request_id: &str, command: RestartCommand) -> RequestEnvelope {
    envelope(
        request_id,
        RequestBody::Command(Command::Lifecycle(LifecycleCommand::Restart(command))),
    )
}

#[tokio::test]
async fn without_the_stop_ingress_nothing_is_published() {
    let (core, publication) = Installed::start_with(true, false).await;
    assert!(
        matches!(publication, Publication::Blocked(installed) if !installed.restart),
        "{publication:?}"
    );
    assert!(!core.backend.hello().has(Capability::SafeRestart));
    core.shutdown().await;
}

#[tokio::test]
async fn status_release_resume_and_stop_run_and_the_planned_restart_is_refused() {
    let (mut core, publication) = Installed::start_with(true, true).await;
    assert_eq!(publication, Publication::Published);
    let mut conn = Conn::open(&core.socket, "darwin-management").await;
    assert!(conn.hello.has(Capability::SafeRestart));
    let epoch = conn.hello.instance_epoch;

    // The status every management client reads first carries the live core epoch.
    let reply = conn
        .call(&restart_query("r-status", RestartQuery::Status))
        .await;
    let ReplyResult::Success(ReplyPayload::Query(QueryReply::Lifecycle(LifecycleReply::Restart(
        RestartReply::Status(status),
    )))) = reply.result
    else {
        panic!("restart status: {reply:?}");
    };
    assert_eq!(status.core_epoch, epoch);

    // Planned restart targets and requests are refused, and nothing is recorded.
    let before = core.untouched();
    let targets = conn
        .call(&restart_query("r-targets", RestartQuery::Targets))
        .await;
    assert_eq!(error_of(&targets).0, ErrorCode::UnsupportedCapability);
    let planned = conn
        .call(&restart_command(
            "op-planned",
            RestartCommand::Request(RestartRequest::Planned(RequestRestart {
                binding: RestartBinding {
                    target_id: id("current"),
                    expected_core_epoch: epoch,
                    target_revision: Revision(1),
                    operation_id: id("op-planned"),
                    interrupt_on_timeout: false,
                },
                confirmed: true,
            })),
        ))
        .await;
    assert_eq!(error_of(&planned).0, ErrorCode::UnsupportedCapability);
    assert_eq!(core.untouched(), before);

    // A resume reaches the leaf (the management effects run here), which refuses the cold graph.
    let item = quarantined(&mut conn, "r-list").await;
    let view = detail(&mut conn, "r-detail", &item.graph_id).await;
    let mut resume = view.binding.clone();
    resume.graph.operation_id = id("op-resume");
    let refused = conn
        .call(&command(
            "op-resume",
            OwnedGraphsCommand::Resume(confirmed(resume)),
        ))
        .await;
    assert_eq!(error_of(&refused).0, ErrorCode::Conflict);
    assert_eq!(core.rows("recovery_graph_control"), before.0);
    assert_eq!(core.rows("recovery_graph_effects"), before.1);

    // A graph in a format this build does not execute is released through the effects.
    rusqlite::Connection::open(&core.config.db_path)
        .unwrap()
        .execute_batch(
            "UPDATE restart_transactions SET format_version = 1;
             UPDATE recovery_manifests SET schema_version = 1;",
        )
        .unwrap();
    let view = detail(&mut conn, "r-legacy", &item.graph_id).await;
    assert!(matches!(view.release, ActionAvailability::Available));
    let mut release = view.binding.clone();
    release.graph.operation_id = id("op-release");
    let accepted = conn
        .call(&command(
            "op-release",
            OwnedGraphsCommand::Release(confirmed(release)),
        ))
        .await;
    assert!(
        matches!(
            accepted.result,
            ReplyResult::Success(ReplyPayload::Command(_))
        ),
        "{accepted:?}"
    );
    core.boot.admin.wait_for_request_slots().await;
    let outcome = storage::Database::read_admin_audit_record(&core.config, "op-release")
        .unwrap()
        .and_then(|record| record.outcome);
    assert_eq!(outcome, Some(storage::admin_audit::AuditOutcome::Succeeded));

    // A clean stop is accepted and handed to the lifecycle's stop owner.
    let stop = conn
        .call(&restart_command(
            "op-stop",
            RestartCommand::Request(RestartRequest::CleanStop(RequestCleanStop {
                expected_core_epoch: epoch,
                operation_id: id("op-stop"),
                confirmed: true,
                observation: None,
            })),
        ))
        .await;
    assert!(
        matches!(stop.result, ReplyResult::Success(ReplyPayload::Command(_))),
        "{stop:?}"
    );
    let driver = core.driver.as_mut().unwrap();
    assert!(
        driver
            .decide_next_public_stop_for_test(|| Err("not stopped in this test".into()))
            .await
            .is_none()
    );
    core.shutdown().await;
}
