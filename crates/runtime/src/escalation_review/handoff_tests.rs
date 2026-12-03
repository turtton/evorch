//! Ordered handoffs from reviews that started before another review suspended the run.
use super::*;
use tokio::sync::Notify;

async fn pending_handoff(new_input: bool, suspend_again: bool) {
    let mut fixture = Fixture::new(true);
    fixture.gate.human_timeout = Duration::ZERO;
    for _ in 1..CONSECUTIVE_DENIAL_LIMIT {
        fixture.deny("earlier").await;
    }
    let entered = Notify::new();
    let release = Notify::new();
    let mut events = fixture.gate.bus.subscribe();
    let pending = fixture.gate.arbitrate(
        &fixture.ctx,
        "shell escalation",
        |_| async {
            fixture.reviewed.fetch_add(1, Ordering::SeqCst);
            entered.notify_one();
            release.notified().await;
            Ok((
                ReviewVerdict::Deny {
                    reason: "late policy denial".into(),
                },
                None,
            ))
        },
        || async {
            fixture.asked.fetch_add(1, Ordering::SeqCst);
            fixture
                .gate
                .human(
                    &fixture.ctx,
                    "inspection",
                    "inspect",
                    ShellAccess::Host,
                    tools::tools::shell_escalation::ShellOperation::Start,
                )
                .await
        },
    );
    let reach_limit = async {
        entered.notified().await;
        fixture.deny("threshold denial").await;
        assert_eq!(fixture.denials(&fixture.ctx), CONSECUTIVE_DENIAL_LIMIT);
        if new_input {
            fixture
                .run
                .add_user_request(&fixture.ctx.run_id, "new user request");
            if suspend_again {
                fixture.suspend().await;
            }
        }
        release.notify_one();
    };
    let (decision, ()) = tokio::join!(pending, reach_limit);
    if new_input {
        assert!(matches!(decision, EscalationDecision::Deny { reason }
            if reason.contains("review context changed during review")));
        assert_eq!(
            fixture.denials(&fixture.ctx),
            if suspend_again {
                CONSECUTIVE_DENIAL_LIMIT
            } else {
                0
            },
            "old verdict cannot revive the streak"
        );
    } else {
        assert!(refused_without_review(&decision), "{}", describe(&decision));
        assert!(describe(&decision).contains(if suspend_again {
            "last: denial 3"
        } else {
            "last: threshold denial"
        }));
        assert_eq!(fixture.denials(&fixture.ctx), CONSECUTIVE_DENIAL_LIMIT + 1);
        {
            assert_eq!(
                fixture
                    .runtime
                    .shared
                    .escalation_denials
                    .suspension(Fixture::run_id(&fixture.ctx), 0)
                    .as_deref(),
                Some("late policy denial")
            );
        }
    }
    assert_eq!(
        fixture.reviewed(),
        4 + usize::from(suspend_again) * CONSECUTIVE_DENIAL_LIMIT as usize
    );
    assert_eq!(
        fixture.asked(),
        3 + usize::from(suspend_again) * CONSECUTIVE_DENIAL_LIMIT as usize
    );
    let dialogs = events
        .drain_pending_snapshot()
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::Tool(event_bus::ToolEvent::ApprovalRequested { .. })
            )
        })
        .count();
    assert_eq!(dialogs, 0, "no new dialog after suspension");
}

async fn handoff_admitted_before_threshold() {
    let fixture = Fixture::new(true);
    for _ in 1..CONSECUTIVE_DENIAL_LIMIT {
        fixture.deny("earlier").await;
    }
    let admitted = Notify::new();
    let release = Notify::new();
    let mut events = fixture.gate.bus.subscribe();
    let pending = fixture.gate.arbitrate(
        &fixture.ctx,
        "shell escalation",
        |_| async {
            Ok((
                ReviewVerdict::Deny {
                    reason: "policy denial".into(),
                },
                None,
            ))
        },
        || async {
            // The gate's suspension check has admitted this handoff, but no
            // ApprovalRequested event has been emitted yet.
            admitted.notify_one();
            release.notified().await;
            fixture
                .gate
                .human(
                    &fixture.ctx,
                    "inspection",
                    "inspect",
                    ShellAccess::Host,
                    tools::tools::shell_escalation::ShellOperation::Start,
                )
                .await
        },
    );
    let threshold_then_answer = async {
        admitted.notified().await;
        assert!(
            !events.drain_pending_snapshot().iter().any(|event| matches!(
                event.kind,
                EventKind::Tool(event_bus::ToolEvent::ApprovalRequested { .. })
            ))
        );
        fixture.deny("threshold denial").await;
        assert_eq!(fixture.denials(&fixture.ctx), CONSECUTIVE_DENIAL_LIMIT);
        assert!(
            fixture
                .runtime
                .shared
                .escalation_denials
                .suspension(Fixture::run_id(&fixture.ctx), 0)
                .is_some()
        );
        // Only after the third denial is recorded may the admitted handoff
        // publish its dialog. This ordering is intentionally allowed.
        release.notify_one();
        loop {
            if let EventKind::Tool(event_bus::ToolEvent::ApprovalRequested { call_id, .. }) =
                events.recv().await.unwrap().kind
            {
                assert_eq!(fixture.denials(&fixture.ctx), CONSECUTIVE_DENIAL_LIMIT);
                sandbox::approval::ApprovalRegistry::for_bus(&fixture.gate.bus)
                    .resolve_presented(&(call_id), true, sandbox::approval::ApprovalProvenance::CLI)
                    .expect("resolve live approval");
                break;
            }
        }
    };
    let (decision, ()) = tokio::join!(pending, threshold_then_answer);
    assert!(matches!(decision, EscalationDecision::Approve));
    assert_eq!(
        fixture.denials(&fixture.ctx),
        0,
        "valid human approval resets"
    );
}

#[tokio::test]
async fn concurrent_fallback_handoff_admitted_before_threshold_can_open_dialog_afterward() {
    handoff_admitted_before_threshold().await;
}

#[tokio::test]
async fn concurrent_old_generation_fallback_cannot_bypass_new_generation_suspension() {
    pending_handoff(true, true).await;
}

#[tokio::test]
async fn concurrent_deny_fallback_does_not_open_dialog_after_suspension() {
    pending_handoff(false, false).await;
}

#[tokio::test]
async fn new_user_input_invalidates_a_pending_handoff_even_if_suspension_is_lifted() {
    pending_handoff(true, false).await;
}
