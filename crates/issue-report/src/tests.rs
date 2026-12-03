use super::*;
use serde_json::json;

#[test]
fn report_input_round_trips_without_debug_exposure() {
    let input = json!({
        "topic": {"code": "NoProgress"},
        "facts": {"severity": "warning", "occurrences": 3,
                  "topic_facts": {"kind": "no_progress", "detector": "escalation_detector", "count": 5}},
        "excerpt": "private-source"
    });
    let draft: IssueDraftInput = serde_json::from_value(input.clone()).unwrap();
    assert_eq!(serde_json::to_value(&draft).unwrap(), input);
    assert!(!format!("{draft:?}").contains("private-source"));
}

#[test]
fn rejects_unknown_and_inconsistent_inputs() {
    let base = json!({
        "topic": {"code": "AgentRunPanicked"},
        "facts": {"severity": "error", "occurrences": 1, "topic_facts": {"kind": "none"}},
        "excerpt": null
    });
    for (path, value) in [
        ("/topic/code", json!("Setup")),
        ("/topic", json!({"code": "RunError", "class": "unknown"})),
        ("/facts/occurrences", json!(0)),
        (
            "/facts/topic_facts",
            json!({"kind": "observer_lagged", "skipped_events": 10}),
        ),
        (
            "/topic",
            json!({"code": "AgentRunPanicked", "unexpected": true}),
        ),
        (
            "/facts/topic_facts",
            json!({"kind": "none", "unexpected": true}),
        ),
        ("/excerpt", json!("x".repeat(MAX_SOURCE_BYTES + 1))),
    ] {
        let mut value_at_path = base.clone();
        *value_at_path.pointer_mut(path).unwrap() = value;
        assert!(
            serde_json::from_value::<IssueDraftInput>(value_at_path).is_err(),
            "{path}"
        );
    }
    let mut input = base;
    input["approved"] = json!(true);
    assert!(serde_json::from_value::<IssueDraftInput>(input).is_err());
}

#[test]
fn only_closed_problem_classification_contributes_to_identity() {
    let input = |detector, count, occurrences, excerpt| {
        IssueDraftInput::new(
            ReportTopic::NoProgress,
            PublicFacts {
                severity: Severity::Warning,
                occurrences: NonZeroU64::new(occurrences).unwrap(),
                topic_facts: TopicFacts::NoProgress {
                    detector,
                    count: Some(count),
                },
            },
            Some(LocalSourceText::new(String::from(excerpt)).unwrap()),
        )
        .unwrap()
    };
    let key = input(ProgressDetector::BudgetTracker, 5, 1, "first").problem_key();
    assert_eq!(
        key,
        input(ProgressDetector::BudgetTracker, 1, 10, "second").problem_key()
    );
    assert_ne!(
        key,
        input(ProgressDetector::EscalationDetector, 5, 1, "first").problem_key()
    );
}
