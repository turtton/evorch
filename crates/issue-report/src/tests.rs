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

#[test]
fn setup_diagnostic_is_a_closed_topic_with_no_excerpt_or_observation_adapter() {
    use registry::{ObservationSource, Producer, SetupProblemClass};
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/setup_diagnostic.json")).unwrap();
    let input: IssueDraftInput = serde_json::from_value(fixture.clone()).unwrap();
    assert_eq!(serde_json::to_value(&input).unwrap(), fixture);
    assert_eq!(
        input.topic().registration().producer.as_str(),
        "setup_support"
    );
    assert_eq!(
        input.topic().registration().producer,
        Producer::SetupSupport
    );
    assert_eq!(
        input.topic().registration().source,
        ObservationSource::SetupSummary
    );
    assert!(input.excerpt().is_none());
    for source in [
        ObservationSource::Diagnostic,
        ObservationSource::RunError,
        ObservationSource::SkillDiagnostic,
        ObservationSource::Lesson,
        ObservationSource::SetupSummary,
    ] {
        assert!(ReportTopic::from_observation(source, "SetupDiagnostic:provider_auth").is_none());
    }
    for (path, value) in [
        ("/topic/class", json!("arbitrary diagnostic")),
        (
            "/topic",
            json!({"code":"SetupDiagnostic","class":"provider_auth","source":"diagnostic"}),
        ),
        (
            "/facts/topic_facts",
            json!({"kind":"observer_lagged","skipped_events":1}),
        ),
        ("/facts/occurrences", json!(0)),
        ("/facts/occurrences", json!(-1)),
        ("/excerpt", json!("must not be accepted")),
    ] {
        let mut bad = fixture.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(
            serde_json::from_value::<IssueDraftInput>(bad).is_err(),
            "{path}"
        );
    }
    let mut counts_changed = fixture;
    counts_changed["facts"]["occurrences"] = json!(7);
    let counts_changed: IssueDraftInput = serde_json::from_value(counts_changed).unwrap();
    assert_eq!(counts_changed.problem_key(), input.problem_key());
    let other = IssueDraftInput::new(
        ReportTopic::SetupDiagnostic {
            class: SetupProblemClass::RouteUnresolved,
        },
        input.facts(),
        None,
    )
    .unwrap();
    assert_ne!(input.problem_key(), other.problem_key());
}
