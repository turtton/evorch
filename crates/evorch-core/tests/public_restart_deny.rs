#![cfg(target_os = "linux")]
//! The sealed product offers no planned restart: listing targets and a confirmed request are
//! refused by the core as unsupported, and an unconfirmed request never leaves the client. The
//! core stays the same process on the same epoch and the run it holds goes on.
//!
//! An unauthenticated Web/Agent request is exercised in
//! `admin_composition::restart::tests` and `public_restart_contracts`.
#[path = "../shared-test-support/product_exec.rs"]
mod product_exec;
#[path = "../shared-test-support/public_restart_product.rs"]
mod public_restart_product;

use product_exec::artifact::ProductArtifact;
use workbench_client::{ClientError, restart::session::AdminError};
use workbench_protocol::{
    ErrorCode, namespaces::lifecycle::RestartPhase, validation::ValidationError,
    wire::InstanceEpoch,
};

#[test]
fn planned_restart_requests_are_refused_as_unsupported_and_the_run_goes_on() {
    let artifact = ProductArtifact::require();
    let evidence = public_restart_product::drive_refusals(&artifact);
    let [targets, confirmed, unconfirmed] = &evidence.refusals;
    for refused in [targets, confirmed] {
        assert!(
            matches!(
                refused,
                AdminError::Client(ClientError::Server(error))
                    if error.code == ErrorCode::UnsupportedCapability
            ),
            "{refused:?}"
        );
    }
    assert!(
        matches!(
            unconfirmed,
            AdminError::Client(ClientError::Invalid(ValidationError::Inconsistent {
                field: "admin.confirmed",
                ..
            }))
        ),
        "{unconfirmed:?}"
    );
    assert_eq!(evidence.statuses.len(), 3);
    for status in &evidence.statuses {
        assert_eq!(status.core_epoch, InstanceEpoch(evidence.epoch_before));
        assert_eq!(status.status.phase, RestartPhase::Running, "{status:?}");
        assert!(status.status.restart_id.is_none(), "{status:?}");
    }
    assert_eq!(evidence.pid_after, evidence.pid_before);
    assert_eq!(evidence.epoch_after, evidence.epoch_before, "no new epoch");
    assert_eq!(evidence.follow_up_run, evidence.run, "the same run goes on");
    assert_eq!(evidence.extra_artifact_processes, 0);
    assert_eq!(
        evidence.provider_requests, 2,
        "one request per turn, none replayed"
    );
    assert_eq!(evidence.restart_transactions, 0);
}

#[test]
#[ignore = "role: the reaper of one supervised family (product_exec::reaper)"]
fn f4p_family_reaper() {
    product_exec::reaper::run();
}
