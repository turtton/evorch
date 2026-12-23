//! The notice of an `activated_claim_requires_chat_resume` failure is used up by the bind of
//! a human's explicit chat continuation, judged from the rows of that same transaction.
//! Integer clocks and synchronous writer completion: no timing assumptions.
use super::*;
use event_bus::LaneReportProducer;
use storage::lane_delivery::{LaneRecoveryFailureKind as Kind, LaneRecoveryReportTarget};

const THREAD: &str = "thread-1";
const REASON: &str = "activated_claim_requires_chat_resume";

fn root_owner() -> LaneDeliveryOwner {
    LaneDeliveryOwner {
        root_run_id: "lead-root".into(),
        generation: 1,
    }
}
fn setup() -> Fixture {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.sql()
        .execute_batch(
            "UPDATE lanes SET root_run_id='lead-root', generation=1 WHERE lane_id='lane-1'",
        )
        .unwrap();
    f.h().upsert_run_context(&snapshot().record).unwrap();
    // The lane's own destination, bound to its root.
    f.h()
        .bind_lane_delivery_destination(THREAD.into(), 0, root_owner(), LaneDestinationAction::Bind)
        .unwrap();
    f
}
fn epoch(f: &Fixture) -> u64 {
    f.h()
        .lane_delivery_destination(THREAD.into())
        .unwrap()
        .unwrap()
        .epoch
}
/// One actual failed wake of the destination's root, with the report fence read just before.
fn fail(f: &Fixture, token: &str, kind: Kind) -> storage::lane_delivery::LaneRecoveryFailure {
    let mut attempt = f
        .h()
        .prepare_lane_destination_recovery(THREAD.into(), epoch(f), root_owner(), token.into())
        .unwrap();
    let lane = f.h().lane("lane-1").unwrap().unwrap();
    attempt.report_target = Some(LaneRecoveryReportTarget {
        lane_id: lane.lane_id,
        management_revision: lane.management_revision,
        generation: lane.generation,
        report_seq: lane.latest_report_seq,
    });
    f.h()
        .record_lane_destination_recovery_failure_of(attempt, 20, kind)
        .unwrap()
}
fn bind(f: &Fixture, owner: LaneDeliveryOwner, action: LaneDestinationAction) {
    f.h()
        .bind_lane_delivery_destination(THREAD.into(), epoch(f), owner, action)
        .unwrap();
}
fn consumed(f: &Fixture) -> Vec<(String, i64)> {
    let sql = f.sql();
    let mut q = sql
        .prepare("SELECT episode_id, notice_consumed FROM lane_recovery_episodes ORDER BY sequence")
        .unwrap();
    q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}
fn current(f: &Fixture) -> Option<event_bus::LaneReport> {
    f.db().lane_current_report("lane-1").unwrap()
}
fn ledger_revision(f: &Fixture) -> i64 {
    f.sql()
        .query_row("SELECT revision FROM lane_state WHERE id=1", [], |r| {
            r.get(0)
        })
        .unwrap()
}

#[test]
fn one_refusal_is_one_suppressed_attempt_with_one_notice_for_the_human() {
    let f = setup();
    let failure = fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
    assert!(failure.newly_suppressed);
    assert_eq!(failure.episode.attempts, 1);
    assert_eq!(failure.episode.state, LaneRecoveryState::Suppressed);
    assert!(failure.episode.is_activated_claim_requires_chat_resume());
    assert!(!failure.episode.is_chat_resume_required());
    let report = failure
        .report
        .expect("the report is written with the episode")
        .report;
    assert_eq!(report.status, LaneStatus::Failed);
    assert_eq!(report.producer, LaneReportProducer::Harness);
    assert_eq!(report.reason_code.as_deref(), Some(REASON));
    assert!(report.needs_human);
    assert!(report.summary.contains("lead-root") && report.summary.contains("Resume"));
    assert_eq!(
        failure.episode.failure_report_ref.as_deref(),
        Some(format!("lane-1:{}", report.report_seq).as_str())
    );
    // The same attempt replayed repeats nothing.
    let replay = fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
    assert!(!replay.newly_suppressed && replay.report.is_none());
    assert_eq!(f.count("lane_notifications WHERE event_kind='failed'"), 1);
    assert_eq!(consumed(&f), [(failure.episode.episode_id, 0)]);
}

#[test]
fn a_chat_continuation_uses_up_the_notice_once_and_leaves_the_history_alone() {
    let f = setup();
    let failure = fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
    let seq = failure.report.unwrap().report.report_seq;
    assert_eq!(current(&f).unwrap().report_seq, seq);
    let notices = f.count("lane_notifications");
    let before = ledger_revision(&f);
    bind(
        &f,
        root_owner(),
        LaneDestinationAction::ExplicitChatContinuation,
    );
    assert_eq!(consumed(&f), [(failure.episode.episode_id.clone(), 1)]);
    assert!(
        current(&f).is_none(),
        "no earlier report is read in its place"
    );
    assert_eq!(ledger_revision(&f), before + 1);
    // The report, its outbox entry and the lane's counters are exactly as written.
    assert_eq!(
        f.h().lane_reports("lane-1", 0, 10).unwrap().reports.len(),
        1
    );
    assert_eq!(f.count("lane_notifications"), notices);
    assert_eq!(
        f.h().lane("lane-1").unwrap().unwrap().latest_report_seq,
        seq
    );
    assert!(
        f.h()
            .lane_report_consumed(
                f.h()
                    .lane_reports("lane-1", 0, 1)
                    .unwrap()
                    .reports
                    .remove(0)
            )
            .unwrap()
    );
    // Applying it again is not a change.
    bind(
        &f,
        root_owner(),
        LaneDestinationAction::ExplicitChatContinuation,
    );
    assert_eq!(ledger_revision(&f), before + 1);
    assert_eq!(consumed(&f), [(failure.episode.episode_id, 1)]);
    // The same state is read after the database is opened again.
    let f = f.reopen();
    assert!(current(&f).is_none());
}

#[test]
fn only_a_chat_continuation_of_the_notice_uses_it_up() {
    // A delivery-only Resume and a rebind are not a human continuing the chat.
    for action in [
        LaneDestinationAction::ExplicitUserResume,
        LaneDestinationAction::Bind,
    ] {
        let f = setup();
        fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
        bind(&f, root_owner(), action);
        assert_eq!(consumed(&f)[0].1, 0, "{action:?}");
        assert_eq!(current(&f).unwrap().reason_code.as_deref(), Some(REASON));
    }
    // Another root or generation than the lane's, and another lane's destination.
    for owner in [
        LaneDeliveryOwner {
            root_run_id: "other-root".into(),
            generation: 1,
        },
        LaneDeliveryOwner {
            root_run_id: "lead-root".into(),
            generation: 2,
        },
    ] {
        let f = setup();
        fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
        bind(
            &f,
            owner.clone(),
            LaneDestinationAction::ExplicitChatContinuation,
        );
        assert_eq!(consumed(&f)[0].1, 0, "{owner:?}");
        assert!(current(&f).is_some());
    }
    let f = setup();
    f.lane(2, LanePolicy::Attached);
    fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
    f.h()
        .bind_lane_delivery_destination(
            "thread-2".into(),
            0,
            root_owner(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    f.h()
        .bind_lane_delivery_destination(
            "thread-2".into(),
            1,
            root_owner(),
            LaneDestinationAction::ExplicitChatContinuation,
        )
        .unwrap();
    assert_eq!(consumed(&f)[0].1, 0, "another lane's continuation");
}

#[test]
fn no_other_report_is_used_up_whatever_its_episode_says() {
    // A saved wait's, a generic restore failure's and a model's own Failed report.
    for kind in [Kind::ChatResumeRequired, Kind::RestoreFailed] {
        let f = setup();
        fail(&f, "t1", kind);
        let latest = current(&f).unwrap();
        assert_ne!(latest.reason_code.as_deref(), Some(REASON));
        bind(
            &f,
            root_owner(),
            LaneDestinationAction::ExplicitChatContinuation,
        );
        assert_eq!(consumed(&f)[0].1, 0, "{kind:?}");
        assert_eq!(current(&f).unwrap().report_seq, latest.report_seq);
    }
    let f = setup();
    fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
    let mut model = report(LaneStatus::Failed);
    model.needs_human = true;
    model.artifact_revision = None;
    model.failure_episode = Some("model-episode".into());
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, model, 30)
        .unwrap();
    bind(
        &f,
        root_owner(),
        LaneDestinationAction::ExplicitChatContinuation,
    );
    assert_eq!(
        consumed(&f)[0].1,
        0,
        "the physical latest is not the notice"
    );
    assert_eq!(current(&f).unwrap().producer, LaneReportProducer::LaneAgent);
    // A later Ready is the latest report, so the notice before it is not touched either.
    let f = setup();
    fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 30)
        .unwrap();
    bind(
        &f,
        root_owner(),
        LaneDestinationAction::ExplicitChatContinuation,
    );
    assert_eq!(consumed(&f)[0].1, 0);
    assert_eq!(current(&f).unwrap().status, LaneStatus::Ready);
}

#[test]
fn a_newer_episode_does_not_hide_the_notice_that_is_still_the_latest_report() {
    let f = setup();
    let first = fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
    // A delivery drive meanwhile saw the source change and began its own episode.
    let mut record = snapshot().record;
    record.messages_json =
        r#"[{"role":"user","content":[{"type":"text","text":"changed source"}]}]"#.into();
    f.h().upsert_run_context(&record).unwrap();
    let second = f
        .h()
        .prepare_lane_destination_recovery(THREAD.into(), epoch(&f), root_owner(), "t2".into())
        .unwrap();
    assert_ne!(second.episode.episode_id, first.episode.episode_id);
    assert_eq!(
        current(&f).unwrap().failure_episode.as_deref(),
        Some(first.episode.episode_id.as_str()),
        "the notice of the resolved episode is still the physical latest report"
    );
    bind(
        &f,
        root_owner(),
        LaneDestinationAction::ExplicitChatContinuation,
    );
    let marks = consumed(&f);
    assert_eq!(marks[0], (first.episode.episode_id, 1));
    assert_eq!(marks[1].1, 0, "the newer episode had no notice of its own");
    assert!(current(&f).is_none());
}

#[test]
fn a_chat_continuation_succeeds_and_uses_nothing_up_when_the_latest_report_cannot_be_decoded() {
    let f = setup();
    let failure = fail(&f, "t1", Kind::ActivatedClaimRequiresChatResume);
    // A later report row that does not decode becomes the latest (reports are immutable).
    f.sql()
        .execute_batch(
            "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,\
                 summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) \
             SELECT lane_id,latest_report_seq+1,management_revision,brief_revision,'working','s',\
                 'not json',0,'[]','lane_agent',4 FROM lanes WHERE lane_id='lane-1';
             UPDATE lanes SET latest_report_seq=latest_report_seq+1 WHERE lane_id='lane-1';",
        )
        .unwrap();
    assert!(
        f.db()
            .lane_current_report("lane-1")
            .unwrap_err()
            .is_data_decode_error()
    );
    let before = ledger_revision(&f);

    bind(
        &f,
        root_owner(),
        LaneDestinationAction::ExplicitChatContinuation,
    );

    assert_eq!(consumed(&f), [(failure.episode.episode_id, 0)]);
    assert_eq!(ledger_revision(&f), before);
}
