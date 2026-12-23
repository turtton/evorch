//! The member and trial counts of `EvaluationGroupSummary`: which state a phase is counted under,
//! saturation, the wire spelling and the validation of what a summary may carry.
use serde_json::json;
use workbench_protocol::namespaces::evaluation::{
    EvaluationGroupSummary, EvaluationMemberCounts, EvaluationMemberPhase, EvaluationTrialCounts,
};

const PHASES: [EvaluationMemberPhase; 7] = [
    EvaluationMemberPhase::Starting,
    EvaluationMemberPhase::RunningTrials,
    EvaluationMemberPhase::Reporting,
    EvaluationMemberPhase::Finished,
    EvaluationMemberPhase::FinishedWithoutReport,
    EvaluationMemberPhase::Failed,
    EvaluationMemberPhase::Unverified,
];

fn summary(extra: serde_json::Value) -> EvaluationGroupSummary {
    let mut value = json!({"group": "20260101-000000", "presence": "present", "phase": "finished",
                           "started_at": "2026-01-01T00:00:00Z", "members_total": 2, "revision": "1"});
    for (key, field) in extra.as_object().unwrap() {
        value[key] = field.clone();
    }
    serde_json::from_value(value).unwrap()
}

#[test]
fn every_phase_is_counted_under_exactly_one_state() {
    for phase in PHASES {
        let mut counts = EvaluationMemberCounts::default();
        counts.add(phase);
        assert_eq!(counts.counted(), 1, "{phase:?}");
        let states = [
            counts.running,
            counts.failed,
            counts.unverified,
            counts.finished,
        ];
        assert_eq!(states.iter().filter(|n| **n == 1).count(), 1, "{phase:?}");
    }
    let mut all = EvaluationMemberCounts::default();
    PHASES.into_iter().for_each(|phase| all.add(phase));
    assert_eq!(
        all,
        EvaluationMemberCounts {
            running: 3,
            failed: 2,
            unverified: 1,
            finished: 1
        }
    );
}

#[test]
fn counts_saturate_instead_of_wrapping() {
    let mut members = EvaluationMemberCounts {
        running: u32::MAX,
        failed: u32::MAX,
        unverified: 0,
        finished: 0,
    };
    members.add(EvaluationMemberPhase::Starting);
    assert_eq!(members.running, u32::MAX);
    assert_eq!(members.counted(), u32::MAX);

    let mut trials = EvaluationTrialCounts {
        planned: u32::MAX,
        running: 1,
        ..EvaluationTrialCounts::default()
    };
    trials.add(&EvaluationTrialCounts {
        planned: 5,
        running: 2,
        failed: 3,
        ..EvaluationTrialCounts::default()
    });
    assert_eq!(
        (trials.planned, trials.running, trials.failed),
        (u32::MAX, 3, 3)
    );
}

#[test]
fn counts_round_trip_and_an_older_summary_without_them_still_reads() {
    let plain = summary(json!({}));
    assert!(plain.member_counts.is_none() && plain.trial_counts.is_none());
    let written = serde_json::to_value(&plain).unwrap();
    assert!(written.get("member_counts").is_none() && written.get("trial_counts").is_none());

    let counted = summary(json!({
        "member_counts": {"running": 1, "failed": 1, "unverified": 0, "finished": 0},
        "trial_counts": {"planned": 4, "queued": 0, "running": 1, "finished": 2,
                         "failed": 1, "interrupted": 0, "unavailable": 0, "unverified": 0}}));
    counted.validate().unwrap();
    let back: EvaluationGroupSummary =
        serde_json::from_value(serde_json::to_value(&counted).unwrap()).unwrap();
    assert_eq!(back, counted);
}

#[test]
fn only_a_present_group_carries_counts() {
    let members = json!({"running": 0, "failed": 0, "unverified": 0, "finished": 1});
    let trials = json!({"planned": 1, "queued": 0, "running": 0, "finished": 1,
                        "failed": 0, "interrupted": 0, "unavailable": 0, "unverified": 0});
    for presence in ["missing", "problem"] {
        for extra in [
            json!({"presence": presence, "member_counts": members}),
            json!({"presence": presence, "trial_counts": trials}),
        ] {
            let error = summary(extra).validate().unwrap_err();
            assert_eq!(error.field(), "member_counts", "{presence}");
        }
    }
    summary(json!({"member_counts": members, "trial_counts": trials}))
        .validate()
        .unwrap();
}

#[test]
fn more_members_counted_than_the_group_has_is_refused() {
    let at_total = json!({"running": 1, "failed": 1, "unverified": 0, "finished": 0});
    summary(json!({"member_counts": at_total}))
        .validate()
        .unwrap();
    let over = json!({"running": 1, "failed": 1, "unverified": 1, "finished": 0});
    let error = summary(json!({"member_counts": over}))
        .validate()
        .unwrap_err();
    assert_eq!(error.field(), "member_counts");
}
