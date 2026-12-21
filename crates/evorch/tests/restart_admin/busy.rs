//! The Core may seal admin reads before it sends its final lifecycle event.
use super::{fake_core::*, flows::operation_reads, harness::*};
use std::future::pending;
use workbench_protocol::{
    ErrorCode, RetryAdvice, WorkbenchError,
    namespaces::lifecycle::{AdminOutcome, RestartPhase},
};

const PAUSED: &str = "management reads are unavailable";
const PHASES: [Readback; 2] = [Readback::Operation, Readback::StatusFor];

#[tokio::test]
async fn a_busy_read_after_sealing_keeps_the_final_event_and_only_reads_the_original_operation() {
    for phase in PHASES {
        let env = env();
        let a = core(&env, 7);
        let run = Run::new();
        let (code, driven) = both(
            run.drive(&env, request(true, false), &NONE, pending()),
            async {
                a.wait_for(|s| s.served_status.len() >= 2).await;
                a.set_phase(RestartPhase::Sealed);
                run.err.wait_contains("restart phase: sealed").await;
                a.state().busy_read = Some(phase);
                a.set_phase(RestartPhase::Finalizing);
                run.err.wait_contains(PAUSED).await;
                let op = the_operation(&a);
                let reads = operation_reads(&a);
                // A queued notification must not cause a fresh read.
                a.set_phase(RestartPhase::ShuttingDown);
                a.announce_handoff();
                let b = core(&env, 8);
                b.complete_operation(&op, AdminOutcome::Succeeded);
                (b, op, reads)
            },
        )
        .await;
        assert_eq!(code, 0, "{}", run.err.text());
        let (b, op, reads) = driven.unwrap();
        assert_eq!(a.restart_commands().len(), 1);
        assert_eq!(operation_reads(&a), reads);
        assert!(b.restart_commands().is_empty());
        assert_eq!(operation_reads(&b), [op]);
        assert!(run.out.text().contains("epoch 7 to 8"));
        assert!(!run.err.text().contains("nothing was changed"));
    }
}

#[tokio::test]
async fn a_capacity_refusal_is_never_restart_evidence() {
    for phase in PHASES {
        let env = env();
        let a = core(&env, 7);
        a.state().busy_read = Some(phase);
        let run = Run::new();
        let (code, _) = both(
            run.drive(&env, request(true, false), &NONE, pending()),
            async {
                run.err.wait_contains(PAUSED).await;
                a.stop_by_ref();
            },
        )
        .await;
        assert_eq!(code, 1);
        assert!(
            run.err.text().contains("not treated as a planned restart"),
            "{}",
            run.err.text()
        );
        assert!(!run.err.text().contains("nothing was changed"));
        assert_eq!(operation_reads(&a), [the_operation(&a)]);
        assert_eq!(a.restart_commands().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn open_busy_connection_expires_without_sending_or_polling_again() {
    for phase in PHASES {
        let env = env();
        let a = core(&env, 7);
        a.state().busy_read = Some(phase);
        let run = Run::new();
        let code = run
            .drive(&env, request(true, false), &NONE, pending())
            .await;
        let op = the_operation(&a);
        assert_eq!(code, 1);
        let err = run.err.text();
        assert!(
            err.contains(&op) && err.contains("outcome is unknown") && err.contains("not resent"),
            "{err}"
        );
        assert_eq!(operation_reads(&a), [op]);
        assert_eq!(a.restart_commands().len(), 1);
    }
}

#[tokio::test]
async fn interrupting_a_busy_read_does_not_send_a_cancel() {
    for phase in PHASES {
        let env = env();
        let a = core(&env, 7);
        a.state().busy_read = Some(phase);
        let run = Run::new();
        let code = run
            .drive(
                &env,
                request(true, false),
                &NONE,
                run.err.wait_contains(PAUSED),
            )
            .await;
        assert_eq!(code, 130);
        assert_eq!(operation_reads(&a), [the_operation(&a)]);
        assert_eq!(a.restart_commands().len(), 1);
    }
}

#[tokio::test]
async fn a_diagnostic_refusal_cannot_revoke_a_terminal_operation() {
    for (outcome, expected) in [
        (AdminOutcome::Succeeded, 0),
        (AdminOutcome::Failed, 1),
        (AdminOutcome::Cancelled, 1),
        (AdminOutcome::Conflict, 1),
    ] {
        let env = env();
        let a = core(&env, 7);
        let run = Run::new();
        let (code, _) = both(
            run.drive(&env, request(true, false), &NONE, pending()),
            async {
                a.wait_for(|s| s.served_status.len() >= 2).await;
                a.complete_operation(&the_operation(&a), outcome);
                a.state().busy_read = Some(Readback::StatusFor);
                a.set_phase(RestartPhase::Running);
            },
        )
        .await;
        assert_eq!(code, expected, "{}", run.err.text());
        assert!(!run.err.text().contains(PAUSED));
        assert!(!run.err.text().contains("nothing was changed"));
        assert_eq!(a.restart_commands().len(), 1);
    }
}

#[tokio::test]
async fn a_refused_command_still_reports_that_nothing_changed() {
    let env = env();
    let a = core(&env, 7);
    a.state().on_request = OnRequest::Reject(WorkbenchError::new(
        ErrorCode::Busy,
        "no slot",
        RetryAdvice::Never,
    ));
    let run = Run::new();
    assert_eq!(
        run.drive(&env, request(true, false), &NONE, pending())
            .await,
        1
    );
    assert!(run.err.text().contains("nothing was changed"));
    assert!(operation_reads(&a).is_empty());
}
