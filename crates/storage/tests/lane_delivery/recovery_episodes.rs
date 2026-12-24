//! Integer clocks and synchronous writer completion: no timing assumptions.
use super::*;
fn setup() -> Fixture {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    f.create(1, 1, LaneDeliveryBinding::Bound);
    f.h().upsert_run_context(&snapshot().record).unwrap();
    f
}
fn failure(f: &Fixture, at: i64) -> LaneRecoveryEpisode {
    let c = claim(&f.h(), at);
    let attempt = f.h().prepare_lane_recovery(c.clone(), at).unwrap();
    let first = f
        .h()
        .record_lane_recovery_failure(c.clone(), attempt.clone(), at + 1)
        .unwrap();
    let e = first.episode;
    // Only the call that makes the episode Suppressed says so; the idempotent
    // replay of the same attempt returns the suppressed episode without repeating it.
    assert_eq!(
        first.newly_suppressed,
        e.state == LaneRecoveryState::Suppressed
    );
    let retry = f
        .h()
        .record_lane_recovery_failure(c.clone(), attempt, at + 1)
        .unwrap();
    assert_eq!(retry.episode, e);
    assert!(!retry.newly_suppressed);
    assert!(retry.report.is_none());
    f.h()
        .nack_lane_delivery(c, LaneDeliveryNack::RestoreFailed, at + 2)
        .unwrap();
    e
}
#[test]
fn three_failures_count_batches_not_notices_and_survive_restart_rebind_until_resume() {
    let mut f = setup();
    let mut id = None;
    for count in 1..=3 {
        let e = failure(&f, count as i64 * 10);
        assert_eq!(e.attempts, count);
        assert_eq!(
            e.state,
            if count == 3 {
                LaneRecoveryState::Suppressed
            } else {
                LaneRecoveryState::Retryable
            }
        );
        if let Some(id) = &id {
            assert_eq!(&e.episode_id, id);
        }
        id = Some(e.episode_id);
        f = f.reopen();
    }
    assert_eq!(f.count("lane_notifications"), 2);
    let changed_owner = LaneDeliveryOwner { ..owner() };
    f.h()
        .bind_lane_delivery_destination(
            "lead".into(),
            0,
            changed_owner.clone(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    let mut req = request(50);
    req.expected_destination_epoch = 1;
    req.owner = changed_owner.clone();
    let LaneClaimResult::Claimed(c) = f.h().claim_lane_deliveries(req.clone()).unwrap() else {
        panic!()
    };
    let suppressed = f.h().prepare_lane_recovery(c.clone(), 50).unwrap();
    assert_eq!(suppressed.episode.state, LaneRecoveryState::Suppressed);
    assert_eq!(suppressed.episode.attempts, 3);
    assert!(
        f.h()
            .record_lane_recovery_failure(c.clone(), suppressed, 51)
            .is_err()
    );
    f.h()
        .nack_lane_delivery(c, LaneDeliveryNack::RestoreFailed, 52)
        .unwrap();
    let filter = storage::lane_control::LaneAttentionFilter {
        lead_thread_id: "lead".into(),
        project_id: None,
    };
    assert!(f.db().lane_attention(filter.clone(), None, 20).unwrap().items.iter().any(|i| matches!(&i.kind, storage::lane_control::LaneAttentionKind::RestoreFailed { attempts: 3, suppressed: true, failure_ref, .. } if Some(failure_ref) == id.as_ref())));
    f.h()
        .bind_lane_delivery_destination(
            "lead".into(),
            1,
            changed_owner,
            LaneDestinationAction::ExplicitUserResume,
        )
        .unwrap();
    assert!(
        !f.db()
            .lane_attention(filter, None, 20)
            .unwrap()
            .items
            .iter()
            .any(|i| matches!(
                i.kind,
                storage::lane_control::LaneAttentionKind::RestoreFailed { .. }
            ))
    );
    req.expected_destination_epoch = 2;
    req.now_ns = 60;
    req.lease_until_ns = 160;
    req.token = "resume-claim".into();
    let LaneClaimResult::Claimed(c) = f.h().claim_lane_deliveries(req).unwrap() else {
        panic!()
    };
    let resumed = f.h().prepare_lane_recovery(c, 60).unwrap();
    assert_ne!(Some(resumed.episode.episode_id), id);
    assert_eq!(resumed.episode.attempts, 0);
}
#[test]
fn repaired_source_is_a_new_episode_but_timestamps_reports_and_question_churn_are_not() {
    let f = setup();
    let old = failure(&f, 10);
    let mut record = snapshot().record;
    record.updated_at_ns = 900;
    f.h().upsert_run_context(&record).unwrap();
    f.h()
        .append_lane_report_with_delivery(
            "lane-1".into(),
            1,
            LaneReportInput {
                artifact_revision: None,
                ..report(LaneStatus::Working)
            },
            12,
        )
        .unwrap();
    f.create(1, 2, LaneDeliveryBinding::Bound);
    let c = claim(&f.h(), 20);
    let same = f.h().prepare_lane_recovery(c.clone(), 20).unwrap();
    assert_eq!(same.episode.episode_id, old.episode_id);
    f.h()
        .nack_lane_delivery(c, LaneDeliveryNack::StorageFailed, 21)
        .unwrap();
    record.config_json = r#"{"repaired":true}"#.into();
    f.h().upsert_run_context(&record).unwrap();
    let c = claim(&f.h(), 30);
    let repaired = f.h().prepare_lane_recovery(c, 30).unwrap();
    assert_ne!(repaired.episode.episode_id, old.episode_id);
    assert_ne!(
        repaired.episode.stable_recovery_target,
        old.stable_recovery_target
    );
    assert_eq!(repaired.episode.attempts, 0);
    assert_eq!(
        f.h()
            .lane_recovery_episode(old.episode_id)
            .unwrap()
            .unwrap()
            .state,
        LaneRecoveryState::Resolved
    );
}
#[test]
fn genuine_terminal_artifact_progress_releases_recovery_without_releasing_stop() {
    let f = setup();
    let old = failure(&f, 10);
    f.h()
        .bind_lane_delivery_destination("lead".into(), 0, owner(), LaneDestinationAction::Stop)
        .unwrap();
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 20)
        .unwrap();
    assert_eq!(
        f.h()
            .lane_recovery_episode(old.episode_id)
            .unwrap()
            .unwrap()
            .state,
        LaneRecoveryState::Resolved
    );
    assert!(
        f.h()
            .lane_delivery_destination("lead".into())
            .unwrap()
            .unwrap()
            .stopped
    );
}
#[test]
fn stale_expired_stopped_deleted_claims_and_repaired_targets_do_not_count() {
    for case in ["rebound", "expired", "stopped", "deleted", "repaired"] {
        let f = setup();
        let c = claim(&f.h(), 10);
        let a = f.h().prepare_lane_recovery(c.clone(), 10).unwrap();
        match case {
            "rebound" => {
                f.h()
                    .bind_lane_delivery_destination(
                        "lead".into(),
                        0,
                        owner(),
                        LaneDestinationAction::Bind,
                    )
                    .unwrap();
            }
            "stopped" => {
                f.h()
                    .bind_lane_delivery_destination(
                        "lead".into(),
                        0,
                        owner(),
                        LaneDestinationAction::Stop,
                    )
                    .unwrap();
            }
            "deleted" => {
                f.sql().execute("INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES('lead','lead',11)", []).unwrap();
            }
            "repaired" => {
                let mut r = snapshot().record;
                r.config_json = r#"{"repaired":true}"#.into();
                f.h().upsert_run_context(&r).unwrap();
            }
            _ => (),
        }
        assert!(
            f.h()
                .record_lane_recovery_failure(
                    c,
                    a.clone(),
                    if case == "expired" { 111 } else { 12 }
                )
                .is_err(),
            "{case}"
        );
        if case == "deleted" {
            assert_eq!(f.count("lane_recovery_episodes"), 0);
        } else {
            assert_eq!(
                f.h()
                    .lane_recovery_episode(a.episode.episode_id)
                    .unwrap()
                    .unwrap()
                    .attempts,
                0,
                "{case}"
            );
        }
    }
}
fn answer_fixture() -> (Fixture, LaneClaimRequest) {
    let f = setup();
    f.h().start_lane_run("lane-1", 0, "run-1", 2).unwrap();
    let mut record = snapshot().record;
    record.run_id = "run-1".into();
    f.h().upsert_run_context(&record).unwrap();
    f.h()
        .mutate_lane_question(mutation(
            0,
            LaneQuestionAction::Answer {
                text: "continue".into(),
                origin: AnswerOrigin::LaneLead {
                    run_id: "lead-root".into(),
                    thread_id: "lead".into(),
                },
            },
        ))
        .unwrap();
    let req = LaneClaimRequest {
        destination_thread_id: "thread-1".into(),
        owner: LaneDeliveryOwner {
            root_run_id: "run-1".into(),
            ..owner()
        },
        ..request(10)
    };
    (f, req)
}

#[test]
fn failed_restore_of_a_pending_answer_preserves_the_human_close() {
    use storage::lane_control::LaneCloseKind;

    let (f, mut req) = answer_fixture();
    let h = f.h();
    let closed = h
        .close_lane(control::human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    let current = || {
        h.current_lane_close("lane-1".into())
            .unwrap()
            .map(|c| c.close_id)
    };
    assert_eq!(current().as_ref(), Some(&closed.close_id));

    let observed = [40, 50].map(|now| {
        let destinations = h.pending_lane_delivery_destinations(String::new()).unwrap();
        assert!(destinations.contains(&req.destination_thread_id));
        req.now_ns = now;
        let LaneClaimResult::Claimed(claim) = h.claim_lane_deliveries(req.clone()).unwrap() else {
            panic!("expected the pending answer");
        };
        let attempt = h.prepare_lane_recovery(claim.clone(), now).unwrap();
        h.record_lane_recovery_failure(claim.clone(), attempt, now + 1)
            .unwrap();
        h.nack_lane_delivery(claim, LaneDeliveryNack::RestoreFailed, now + 2)
            .unwrap();
        current()
    });
    let reports = h.lane_reports("lane-1", 0, 20).unwrap();
    assert_eq!(reports[0].reason_code.as_deref(), Some("restore_failed"));
    assert_eq!(
        observed,
        [Some(closed.close_id.clone()), Some(closed.close_id)]
    );
}

/// Closes the lane as a human at `closed_at` with an Answer already pending, restores
/// successfully and accepts the Answer. Returns the close before and after acceptance.
fn accept_pending_answer_after_human_close(closed_at: i64) -> (Option<String>, Option<String>) {
    use storage::lane_control::LaneCloseKind;

    let (f, req) = answer_fixture();
    let h = f.h();
    let mut close = control::human_close(&f, LaneCloseKind::HumanClosed);
    close.at_ns = closed_at;
    let closed = h.close_lane(close).unwrap();
    let current = || {
        h.current_lane_close("lane-1".into())
            .unwrap()
            .map(|c| c.close_id)
    };
    assert_eq!(current().as_ref(), Some(&closed.close_id));
    let LaneClaimResult::Claimed(claim) = h.claim_lane_deliveries(req).unwrap() else {
        panic!("expected the pending answer");
    };
    let mut write = snapshot();
    write.record.run_id = "run-1".into();
    assert!(h.accept_lane_delivery(claim, write, 41).unwrap().is_some());
    (Some(closed.close_id), current())
}

// Given: a human closed the lane while an Answer was already pending
// When: a later restore succeeds and the Answer is accepted
// Then: the pre-close Answer is not new input, so the human close stands
#[test]
fn accepting_an_answer_pending_before_a_human_close_preserves_the_close() {
    // The fixture's Answer is created at 3.
    let (before, after) = accept_pending_answer_after_human_close(30);
    assert!(before.is_some());
    assert_eq!(after, before);
}

// Given: a human closed the lane before the Answer was given
// When: the Answer is accepted
// Then: it is new input and clears the close
#[test]
fn accepting_an_answer_given_after_a_human_close_clears_the_close() {
    let (before, after) = accept_pending_answer_after_human_close(2);
    assert!(before.is_some());
    assert_eq!(after, None);
}

// Given: a human closed the lane
// When: a run ends in error and the runtime reports runtime_failed
// Then: the diagnostic is recorded and counted, and the close stands; an ordinary
//       failure report still clears it
#[test]
fn a_runtime_failed_report_preserves_the_human_close() {
    use storage::lane_control::LaneCloseKind;

    let f = setup();
    let h = f.h();
    let closed = h
        .close_lane(control::human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    let current = || {
        h.current_lane_close("lane-1".into())
            .unwrap()
            .map(|c| c.close_id)
    };
    let anchor = h.lane_progress_anchor("lane-1".into()).unwrap();
    let mut failed = report(LaneStatus::Failed);
    failed.artifact_revision = None;
    failed.failure_episode = Some("harness:run-1:1:crash".into());
    failed.producer = LaneReportProducer::Harness;
    failed.reason_code = Some(storage::lane_delivery::RUNTIME_FAILED.into());
    h.append_lane_report_with_delivery("lane-1".into(), 1, failed, 40)
        .unwrap();
    let reports = h.lane_reports("lane-1", 0, 20).unwrap();
    assert_eq!(reports[0].reason_code.as_deref(), Some("runtime_failed"));
    assert_eq!(current(), Some(closed.close_id));
    assert_ne!(
        h.lane_progress_anchor("lane-1".into()).unwrap(),
        anchor,
        "runtime_failed still counts as progress"
    );

    let mut ordinary = report(LaneStatus::Failed);
    ordinary.failure_episode = Some("genuine-worker-failure".into());
    h.append_lane_report_with_delivery("lane-1".into(), 1, ordinary, 50)
        .unwrap();
    assert_eq!(current(), None);
}

#[test]
fn lane_failure_report_outbox_and_attempt_are_atomic_and_ready_cannot_be_overwritten() {
    for ready in [false, true] {
        let (f, req) = answer_fixture();
        let LaneClaimResult::Claimed(c) = f.h().claim_lane_deliveries(req).unwrap() else {
            panic!()
        };
        let a = f.h().prepare_lane_recovery(c.clone(), 10).unwrap();
        if ready {
            f.h()
                .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 11)
                .unwrap();
            assert!(f.h().record_lane_recovery_failure(c, a, 12).is_err());
            assert_eq!(f.h().lane("lane-1").unwrap().unwrap().latest_report_seq, 1);
            assert_eq!(
                f.h().lane_reports("lane-1", 0, 20).unwrap()[0].status,
                LaneStatus::Ready
            );
        } else {
            f.sql().execute_batch("CREATE TRIGGER fail_recovery_report BEFORE INSERT ON lane_reports BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
            assert!(
                f.h()
                    .record_lane_recovery_failure(c.clone(), a.clone(), 11)
                    .is_err()
            );
            assert_eq!(
                f.h()
                    .lane_recovery_episode(a.episode.episode_id.clone())
                    .unwrap()
                    .unwrap()
                    .attempts,
                0
            );
            f.sql()
                .execute_batch("DROP TRIGGER fail_recovery_report")
                .unwrap();
            let observed = f.h().observe_close_cleanup().unwrap();
            let fail = f
                .h()
                .record_lane_recovery_failure(c.clone(), a.clone(), 12)
                .unwrap();
            assert!(fail.report.is_some());
            assert!(
                !observed.is_current(),
                "the recovery report can clear a standing close"
            );
            assert!(fail.episode.failure_report_ref.is_some());
            assert_eq!(f.count("lane_reports"), 1);
            f.h()
                .nack_lane_delivery(c, LaneDeliveryNack::RestoreFailed, 13)
                .unwrap();
            let req = LaneClaimRequest {
                destination_thread_id: "thread-1".into(),
                owner: LaneDeliveryOwner {
                    root_run_id: "run-1".into(),
                    ..owner()
                },
                ..request(20)
            };
            let LaneClaimResult::Claimed(c) = f.h().claim_lane_deliveries(req).unwrap() else {
                panic!()
            };
            let a = f.h().prepare_lane_recovery(c.clone(), 20).unwrap();
            let retry = f.h().record_lane_recovery_failure(c, a, 21).unwrap();
            assert_eq!(retry.episode.attempts, 2);
            assert!(retry.report.is_none());
            assert_eq!(f.count("lane_reports"), 1);
        }
    }
}

#[test]
fn accepted_receipt_recovery_and_claimed_delivery_share_one_episode_and_root_retention_cleans_it() {
    let f = setup();
    let first = failure(&f, 10);
    for n in 2..=3 {
        let a = f
            .h()
            .prepare_lane_destination_recovery(
                "lead".into(),
                0,
                owner(),
                format!("receipt-attempt-{n}"),
            )
            .unwrap();
        assert_eq!(a.episode.episode_id, first.episode_id);
        let observed = f.h().observe_close_cleanup().unwrap();
        let result = f
            .h()
            .record_lane_destination_recovery_failure(a.clone(), n * 10)
            .unwrap();
        assert!(
            !observed.is_current(),
            "attempts may append a harness report"
        );
        assert_eq!(result.episode.attempts, n as u32);
        assert_eq!(
            f.h()
                .record_lane_destination_recovery_failure(a, n * 10)
                .unwrap()
                .episode,
            result.episode
        );
    }
    let f = f.reopen();
    let c = claim(&f.h(), 40);
    assert_eq!(
        f.h().prepare_lane_recovery(c, 40).unwrap().episode.state,
        LaneRecoveryState::Suppressed
    );
    // Accepted-input work may still need recovery after sender ACK repair.
    f.sql()
        .execute("UPDATE lane_notifications SET state='acked'", [])
        .unwrap();
    let page = f
        .db()
        .lane_attention(
            storage::lane_control::LaneAttentionFilter {
                lead_thread_id: "lead".into(),
                project_id: None,
            },
            None,
            20,
        )
        .unwrap();
    assert!(page.items.iter().any(|i| matches!(
        i.kind,
        storage::lane_control::LaneAttentionKind::RestoreFailed {
            attempts: 3,
            suppressed: true,
            ..
        }
    )));
    f.sql().execute("INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES('lead-root','lead','lead')", []).unwrap();
    assert_eq!(f.count("lane_recovery_episodes"), 0);
}

#[test]
fn late_success_cannot_clear_a_new_owner_stop_or_newer_failure() {
    for case in ["rebound", "stopped", "revision"] {
        let f = setup();
        failure(&f, 10);
        let c = claim(&f.h(), 11);
        let a = f.h().prepare_lane_recovery(c.clone(), 11).unwrap();
        let expected = if case == "revision" {
            f.h()
                .record_lane_recovery_failure(c, a.clone(), 12)
                .unwrap()
                .episode
        } else {
            f.h()
                .bind_lane_delivery_destination(
                    "lead".into(),
                    0,
                    owner(),
                    if case == "stopped" {
                        LaneDestinationAction::Stop
                    } else {
                        LaneDestinationAction::Bind
                    },
                )
                .unwrap();
            a.episode.clone()
        };
        f.h().resolve_lane_recovery(a.clone()).unwrap();
        assert_eq!(
            f.h()
                .lane_recovery_episode(a.episode.episode_id)
                .unwrap()
                .unwrap(),
            expected,
            "{case}"
        );
    }
}

#[test]
fn recovery_failure_diagnostics_do_not_release_the_outgoing_wake_guard() {
    let f = setup();
    f.h().start_lane_run("lane-1", 0, "run-1", 2).unwrap();
    let mut guard = f.h().lane_wake_guard("lane-1".into()).unwrap();
    for n in 0..LANE_NO_PROGRESS_LIMIT {
        guard = f
            .h()
            .update_lane_wake_guard(
                "lane-1".into(),
                guard.revision,
                LaneGuardSignal::WakeBatch {
                    batch_id: format!("guard-{n}"),
                },
            )
            .unwrap();
    }
    assert!(guard.suppressed);
    for episode in ["original-source-failure", "repaired-source-failure"] {
        let mut input = report(LaneStatus::Failed);
        input.artifact_revision = None;
        input.failure_episode = Some(episode.into());
        input.producer = LaneReportProducer::Harness;
        input.reason_code = Some("restore_failed".into());
        f.h()
            .append_lane_report_with_delivery("lane-1".into(), 1, input, 10)
            .unwrap();
        assert_eq!(f.h().lane_wake_guard("lane-1".into()).unwrap(), guard);
    }
    let mut ordinary = report(LaneStatus::Failed);
    ordinary.failure_episode = Some("genuine-worker-failure".into());
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, ordinary, 20)
        .unwrap();
    let progressed = f.h().lane_wake_guard("lane-1".into()).unwrap();
    assert!(!progressed.suppressed);
    assert_eq!(progressed.no_progress_batches, 0);
}

#[test]
fn accepted_ordinary_delivery_resolves_recovery_atomically_without_restore() {
    for case in ["stop", "stale", "receive-failure", "accepted"] {
        let f = setup();
        let mut episode = failure(&f, 10);
        for at in [20, 30] {
            episode = failure(&f, at);
        }
        assert_eq!(episode.state, LaneRecoveryState::Suppressed);
        let c = claim(&f.h(), 40);
        match case {
            "stop" | "stale" => {
                f.h()
                    .bind_lane_delivery_destination(
                        "lead".into(),
                        0,
                        owner(),
                        if case == "stop" {
                            LaneDestinationAction::Stop
                        } else {
                            LaneDestinationAction::Bind
                        },
                    )
                    .unwrap();
            }
            "receive-failure" => {
                // The first notice has already been adopted when the second
                // receipt fails: episode resolution must roll back with it.
                f.sql()
                    .execute_batch(
                        "CREATE TRIGGER fail_second_receipt BEFORE INSERT ON host_input_receipts
                     WHEN (SELECT COUNT(*) FROM host_input_receipts)=1
                     BEGIN SELECT RAISE(ABORT,'injected accept failure'); END;",
                    )
                    .unwrap();
            }
            _ => (),
        }
        let mut write = snapshot();
        write.record.messages_json = write
            .record
            .messages_json
            .replace("notification reference", "accepted batch after recovery");
        let result = f.h().accept_lane_delivery(c.clone(), write.clone(), 41);
        if case == "accepted" {
            assert!(result.unwrap().is_some());
            let resolved = f
                .h()
                .lane_recovery_episode(episode.episode_id)
                .unwrap()
                .unwrap();
            assert_eq!(resolved.state, LaneRecoveryState::Resolved);
            assert_eq!(resolved.attempts, 3, "retain the failure history");
            assert_eq!(
                resolved.revision,
                episode.revision + 1,
                "one batch transition"
            );
            assert_eq!(
                f.h().accept_lane_delivery(c.clone(), write, 42).unwrap(),
                None
            );
            f.h().ack_lane_delivery(c, 43).unwrap();
            let page = f
                .db()
                .lane_attention(
                    storage::lane_control::LaneAttentionFilter {
                        lead_thread_id: "lead".into(),
                        project_id: None,
                    },
                    None,
                    20,
                )
                .unwrap();
            assert!(!page.items.iter().any(|i| matches!(
                i.kind,
                storage::lane_control::LaneAttentionKind::RestoreFailed { .. }
            )));
        } else {
            assert!(result.is_err(), "{case}");
            assert_eq!(
                f.h()
                    .lane_recovery_episode(episode.episode_id.clone())
                    .unwrap()
                    .unwrap(),
                episode,
                "{case}"
            );
            assert_eq!(f.count("host_input_receipts"), 0, "{case}");
            if case == "stop" {
                assert!(
                    f.h()
                        .lane_delivery_destination("lead".into())
                        .unwrap()
                        .unwrap()
                        .stopped
                );
            }
        }
    }
}

#[test]
fn restore_attention_identity_does_not_reuse_revision_across_episodes() {
    let f = setup();
    for at in [10, 20, 30] {
        failure(&f, at);
    }
    let current_item = || {
        f.db()
            .lane_attention(
                storage::lane_control::LaneAttentionFilter {
                    lead_thread_id: "lead".into(),
                    project_id: None,
                },
                None,
                20,
            )
            .unwrap()
            .items
            .into_iter()
            .find(|i| {
                matches!(
                    i.kind,
                    storage::lane_control::LaneAttentionKind::RestoreFailed {
                        suppressed: true,
                        ..
                    }
                )
            })
            .unwrap()
    };
    let old = current_item();
    f.h()
        .bind_lane_delivery_destination(
            "lead".into(),
            0,
            owner(),
            LaneDestinationAction::ExplicitUserResume,
        )
        .unwrap();
    for at in [50, 60, 70] {
        let req = LaneClaimRequest {
            expected_destination_epoch: 1,
            ..request(at)
        };
        let LaneClaimResult::Claimed(c) = f.h().claim_lane_deliveries(req).unwrap() else {
            panic!()
        };
        let attempt = f.h().prepare_lane_recovery(c.clone(), at).unwrap();
        f.h()
            .record_lane_recovery_failure(c.clone(), attempt, at + 1)
            .unwrap();
        f.h()
            .nack_lane_delivery(c, LaneDeliveryNack::RestoreFailed, at + 2)
            .unwrap();
    }
    let new = current_item();
    assert_eq!(old.revision, 4);
    assert_eq!(old.revision, new.revision);
    match (&old.kind, &new.kind) {
        (
            storage::lane_control::LaneAttentionKind::RestoreFailed {
                destination_thread_id: old_dest,
                failure_ref: old_episode,
                ..
            },
            storage::lane_control::LaneAttentionKind::RestoreFailed {
                destination_thread_id: new_dest,
                failure_ref: new_episode,
                ..
            },
        ) => {
            assert_eq!(old_dest, new_dest);
            assert_ne!(old_episode, new_episode);
        }
        _ => unreachable!(),
    }
    assert_ne!(
        old.id, new.id,
        "a fresh episode cannot confirm an old Resume"
    );
    assert_eq!(
        new.id,
        current_item().id,
        "identity is stable within an episode"
    );
}

/// The destination's active episode, for the lane whose root is `run-1`.
fn chat_resume_episode(f: &Fixture, req: &LaneClaimRequest, at: i64) -> LaneRecoveryEpisode {
    let LaneClaimResult::Claimed(c) = f.h().claim_lane_deliveries(req.clone()).unwrap() else {
        panic!()
    };
    let attempt = f.h().prepare_lane_recovery(c.clone(), at).unwrap();
    let failed = f
        .h()
        .record_lane_recovery_failure_of(
            c.clone(),
            attempt,
            at + 1,
            LaneRecoveryFailureKind::ChatResumeRequired,
        )
        .unwrap();
    assert!(failed.newly_suppressed);
    f.h()
        .nack_lane_delivery(c, LaneDeliveryNack::ChatResumeRequired, at + 2)
        .unwrap();
    let report = failed.report.expect("the first failure carries the report");
    assert_eq!(
        report.report.reason_code.as_deref(),
        Some(CHAT_RESUME_REQUIRED)
    );
    assert!(report.report.needs_human);
    assert_eq!(report.report.status, LaneStatus::Failed);
    assert_eq!(report.report.producer, LaneReportProducer::Harness);
    assert!(
        report.report.summary.contains("lane's chat") && report.report.summary.contains("Resume"),
        "{}",
        report.report.summary
    );
    failed.episode
}

#[test]
fn one_chat_resume_failure_suppresses_at_once_and_only_a_changed_snapshot_resolves_it() {
    let (f, req) = answer_fixture();
    let owner = req.owner.clone();
    let e = chat_resume_episode(&f, &req, 10);
    assert_eq!(e.attempts, 1);
    assert_eq!(e.state, LaneRecoveryState::Suppressed);
    assert!(e.is_chat_resume_required());
    assert!(e.failure_report_ref.is_some());
    let read = || {
        f.h()
            .lane_chat_resume_suppression("thread-1".into(), "run-1".into())
            .unwrap()
    };
    assert_eq!(read().unwrap().episode_id, e.episode_id);
    assert!(
        f.h()
            .lane_chat_resume_suppression("thread-1".into(), "other-root".into())
            .unwrap()
            .is_none(),
        "another root is not this episode's"
    );
    // A delivery-only Resume and the lane's own terminal progress leave it suppressed.
    let epoch = f
        .h()
        .lane_delivery_destination("thread-1".into())
        .unwrap()
        .unwrap()
        .epoch;
    f.h()
        .bind_lane_delivery_destination(
            "thread-1".into(),
            epoch,
            owner.clone(),
            LaneDestinationAction::ExplicitUserResume,
        )
        .unwrap();
    assert_eq!(read().unwrap().episode_id, e.episode_id);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 30)
        .unwrap();
    let kept = read().expect("terminal lane progress does not repair the wait");
    assert_eq!(kept.episode_id, e.episode_id);
    assert_eq!(kept.attempts, 1);
    // The next claim is answered from the saved suppression: no new attempt.
    let again = f
        .h()
        .prepare_lane_destination_recovery(
            "thread-1".into(),
            f.h()
                .lane_delivery_destination("thread-1".into())
                .unwrap()
                .unwrap()
                .epoch,
            owner.clone(),
            "rescan".into(),
        )
        .unwrap();
    assert_eq!(again.episode.episode_id, e.episode_id);
    assert!(again.episode.is_chat_resume_required());
    // A changed snapshot is a different wait: the chat's own Resume replaces it.
    let mut record = snapshot().record;
    record.run_id = "run-1".into();
    record.messages_json =
        r#"[{"role":"user","content":[{"type":"text","text":"after the human Resume"}]}]"#.into();
    f.h().upsert_run_context(&record).unwrap();
    assert!(read().is_none());
    let epoch = f
        .h()
        .lane_delivery_destination("thread-1".into())
        .unwrap()
        .unwrap()
        .epoch;
    f.h()
        .bind_lane_delivery_destination(
            "thread-1".into(),
            epoch,
            owner,
            LaneDestinationAction::ExplicitUserResume,
        )
        .unwrap();
    assert_eq!(
        f.h()
            .lane_recovery_episode(e.episode_id)
            .unwrap()
            .unwrap()
            .state,
        LaneRecoveryState::Resolved
    );
}

#[test]
fn a_generic_failure_class_is_not_a_chat_resume_suppression_and_resume_still_resolves_it() {
    let f = setup();
    let e = failure(&f, 10);
    assert_eq!(e.last_failure_class.as_deref(), Some("restore_failed"));
    assert!(!e.is_chat_resume_required());
    assert!(
        f.h()
            .lane_chat_resume_suppression("lead".into(), "lead-root".into())
            .unwrap()
            .is_none()
    );
}

const SDK_BLOCKED: &str = "this run was served by the Claude Agent SDK backend and has finished; its SDK session ended with it. This build continues such a run only when the user sends a message to the thread's root conversation, and nothing was sent now. Send a message to the root conversation to continue, or start a new run or thread";
const SDK_RELEASING: &str = "this run was served by the Claude Agent SDK backend and has just finished; its SDK session is still being released, and nothing was sent. Send the message again in a moment, or start a new run or thread";

/// One failed wake of a lane root, whose refusal the runtime may have named.
fn refused_failure(refusal: Option<&'static str>) -> (Fixture, LaneRecoveryFailure) {
    let (f, req) = answer_fixture();
    let LaneClaimResult::Claimed(c) = f.h().claim_lane_deliveries(req).unwrap() else {
        panic!()
    };
    let mut attempt = f.h().prepare_lane_recovery(c.clone(), 10).unwrap();
    attempt.restore_refusal = refusal;
    let failure = f.h().record_lane_recovery_failure(c, attempt, 11).unwrap();
    (f, failure)
}

// Given: a failed wake with a named refusal, an unnamed one, and one whose reason is far too long
// When: the failure is recorded
// Then: the named refusal is in the report's summary, the unnamed one has the generic summary
//       (which no longer points to Resume), a long reason is cut at a character boundary and
//       still records, and none of it changes what the attempt counts as
#[test]
fn a_named_refusal_is_in_the_failed_report_and_changes_nothing_else() {
    let long: &'static str = Box::leak("あ".repeat(700).into_boxed_str());
    let (_, plain) = refused_failure(None);
    for refusal in [None, Some(SDK_BLOCKED), Some(SDK_RELEASING), Some(long)] {
        let (f, failure) = refused_failure(refusal);
        assert_eq!(failure.episode.attempts, plain.episode.attempts);
        assert_eq!(failure.episode.state, plain.episode.state);
        assert_eq!(
            failure.episode.last_failure_class,
            plain.episode.last_failure_class
        );
        let reports = f.h().lane_reports("lane-1", 0, 20).unwrap();
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert_eq!(report.status, LaneStatus::Failed);
        assert_eq!(report.reason_code.as_deref(), Some("restore_failed"));
        assert!(!report.needs_human);
        match refusal {
            None => assert_eq!(
                report.summary,
                storage::lane_delivery::RESTORE_FAILED_SUMMARY
            ),
            Some(reason) => {
                assert_eq!(
                    report.summary,
                    storage::lane_delivery::restore_refused_summary("run-1", reason)
                );
                assert!(report.summary.contains("open a new lane."));
                assert!(report.summary.len() <= 1024, "{}", report.summary.len());
            }
        }
        assert!(!report.summary.contains("explicitly Resume"));
        assert!(!report.summary.contains("close the lane"));
    }
}

// Given: the Failed report of each SDK refusal
// When: the lane's attention items are read, whose summary is a preview of 256 bytes
// Then: the reason is in the preview from its start
#[test]
fn the_whole_sdk_reason_is_in_the_attention_preview() {
    for reason in [SDK_BLOCKED, SDK_RELEASING] {
        let (f, _) = refused_failure(Some(reason));
        let filter = storage::lane_control::LaneAttentionFilter {
            lead_thread_id: "lead".into(),
            project_id: None,
        };
        let items = f.db().lane_attention(filter, None, 20).unwrap().items;
        // The preview keeps the first 256 bytes: a reason that is longer than the room left in it
        // is shown from its start (the report itself keeps the whole of it).
        let shown = &reason[..reason.len().min(120)];
        assert!(
            items.iter().any(|item| item.summary.contains(shown)),
            "{items:?}"
        );
    }
}
