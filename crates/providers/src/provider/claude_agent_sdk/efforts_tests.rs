use serde_json::{Value, json};

use super::*;

fn rows(value: Value) -> EffortReport {
    EffortReport::parse(Some(&value))
}

fn row(value: &str, resolved: Option<&str>, effort: Value) -> Value {
    json!({"value": value, "resolved": resolved, "effort": effort})
}

fn fields(supports: Option<bool>, levels: Option<&[&str]>) -> Value {
    json!({"supports": supports, "levels": levels})
}

#[test]
fn a_ready_with_or_without_effort_data_or_with_data_of_another_shape_is_read() {
    assert_eq!(EffortReport::parse(None), EffortReport::NotReported);
    assert_eq!(
        EffortReport::parse(Some(&Value::Null)),
        EffortReport::NotReported
    );
    for bad in [
        json!("rows"),
        json!({"value": "x"}),
        json!([1]),
        json!([{"resolved": "claude-x"}]),
        json!([{"value": "bad value"}]),
        json!([{"value": "a", "resolved": "gpt-x"}]),
        json!([{"value": "a", "effort": "yes"}]),
        json!([{"value": "a", "effort": {"supports": "yes"}}]),
        json!([{"value": "a", "effort": {"levels": ["ultra"]}}]),
        json!([{"value": "a", "effort": {"levels": ["low", "low"]}}]),
        json!([{"value": "a", "effort": {"levels": "high"}}]),
        json!(vec![json!({"value": "a"}); 65]),
    ] {
        assert_eq!(rows(bad.clone()), EffortReport::Invalid, "{bad}");
    }
    let report = rows(json!([
        row(
            "opus",
            Some("claude-opus-5-5"),
            fields(Some(true), Some(&["low", "max"]))
        ),
        row("haiku", None, Value::Null),
        row("x", None, json!({"invalid": true})),
        json!({"value": "bare"}),
    ]));
    let EffortReport::Rows(parsed) = report else {
        panic!("rows expected");
    };
    assert_eq!(parsed.len(), 4);
    assert_eq!(
        parsed[0].effort,
        RowEffort::Fields {
            supports: Some(true),
            levels: Some(vec!["low", "max"])
        }
    );
    assert_eq!(parsed[1].effort, RowEffort::NoData);
    assert_eq!(parsed[2].effort, RowEffort::Invalid);
    assert_eq!(parsed[3].resolved, None);
    let EffortReport::Rows(sixty_four) = rows(json!(vec![json!({"value": "a"}); 64])) else {
        panic!("64 rows are the most a report may have");
    };
    assert_eq!(sixty_four.len(), 64);
}

fn levels(report: &EffortReport, model: &str) -> Vec<&'static str> {
    match report.verdict(model) {
        Verdict::Levels(levels) => levels,
        Verdict::Unusable(why) => panic!("{model}: {why:?}"),
    }
}

#[test]
fn a_model_is_matched_by_value_first_then_by_resolved_id_and_only_exactly() {
    let report = rows(json!([
        row("claude-a", None, fields(Some(true), Some(&["low"]))),
        row(
            "alias",
            Some("claude-a"),
            fields(Some(true), Some(&["high", "max"]))
        ),
        row("claude-b", None, Value::Null),
        row(
            "claude-b[1m]",
            None,
            fields(Some(true), Some(&["low", "high"]))
        ),
        row("sonnet", Some("claude-b"), fields(None, Some(&["medium"]))),
    ]));
    // The row of that very value is the one asked, though an alias resolves to it too.
    assert_eq!(levels(&report, "claude-a"), ["low"]);
    // The alias row is matched by its own value.
    assert_eq!(levels(&report, "alias"), ["high", "max"]);
    // `claude-b` has a row without data: the row that resolves to it speaks for it.
    assert_eq!(levels(&report, "claude-b"), ["medium"]);
    // A suffix or a date makes another model.
    assert_eq!(
        report.verdict("claude-b-20250101"),
        Verdict::Unusable(Unusable::NotListed)
    );
    assert_eq!(levels(&report, "claude-b[1m]"), ["low", "high"]);
}

#[test]
fn several_rows_are_intersected_and_incomplete_data_is_unusable() {
    let report = rows(json!([
        row(
            "m",
            None,
            fields(Some(true), Some(&["low", "medium", "high"]))
        ),
        row(
            "m",
            Some("claude-m"),
            fields(None, Some(&["medium", "high", "max"]))
        ),
        row("off", None, fields(Some(false), None)),
        row("off-with-levels", None, fields(Some(false), Some(&["low"]))),
        row("bare", None, fields(Some(true), None)),
        row("bad", None, json!({"invalid": true})),
        row("none", None, Value::Null),
        row("mixed", None, fields(Some(true), Some(&["low"]))),
        row("mixed", None, json!({"invalid": true})),
    ]));
    assert_eq!(levels(&report, "m"), ["medium", "high"]);
    assert_eq!(levels(&report, "off"), Vec::<&str>::new());
    assert_eq!(levels(&report, "off-with-levels"), Vec::<&str>::new());
    assert_eq!(
        report.verdict("bare"),
        Verdict::Unusable(Unusable::NoLevels)
    );
    assert_eq!(
        report.verdict("bad"),
        Verdict::Unusable(Unusable::InvalidFields)
    );
    assert_eq!(
        report.verdict("none"),
        Verdict::Unusable(Unusable::NoEffortFields)
    );
    assert_eq!(
        report.verdict("mixed"),
        Verdict::Unusable(Unusable::InvalidFields)
    );
    assert_eq!(
        report.verdict("absent"),
        Verdict::Unusable(Unusable::NotListed)
    );
    assert_eq!(
        EffortReport::NotReported.verdict("m"),
        Verdict::Unusable(Unusable::NotReported)
    );
    assert_eq!(
        EffortReport::Invalid.verdict("m"),
        Verdict::Unusable(Unusable::InvalidFields)
    );
}

fn guarded(sent_as: Option<&'static str>) -> [ReportedNotCarried; 1] {
    [ReportedNotCarried {
        model: "claude-m",
        level: "xhigh",
        sent_as,
    }]
}

fn all_levels() -> EffortReport {
    rows(json!([row(
        "claude-m",
        None,
        fields(Some(true), Some(&["low", "medium", "high", "xhigh", "max"]))
    )]))
}

#[test]
fn an_effort_is_judged_against_the_reported_levels_and_the_guard() {
    let report = all_levels();
    assert!(judge("claude-m", None, &report, &[]).is_ok());
    assert!(judge("claude-m", Some("xhigh"), &report, &[]).is_ok());

    let low_only = rows(json!([row(
        "claude-m",
        None,
        fields(Some(true), Some(&["low"]))
    )]));
    let refused = judge("claude-m", Some("max"), &low_only, &[]).unwrap_err();
    assert_eq!(refused.kind, RefusalKind::Unsupported);
    assert!(refused.detail.contains("selectable: low)"));

    let unknown = judge("claude-other", Some("high"), &report, &[]).unwrap_err();
    assert_eq!(unknown.kind, RefusalKind::NoData);
    assert!(unknown.detail.contains("model not listed"));

    // A guarded level is refused with what the CLI does, and is not offered as selectable.
    let guard = guarded(Some("high"));
    let carried = judge("claude-m", Some("xhigh"), &report, &guard).unwrap_err();
    assert_eq!(carried.kind, RefusalKind::NotCarried);
    assert!(carried.detail.contains("sends it as \"high\""));
    assert!(carried.detail.contains("selectable: low|medium|high|max."));
    assert!(judge("claude-m", Some("high"), &report, &guard).is_ok());
    let dropped = judge("claude-m", Some("xhigh"), &report, &guarded(None)).unwrap_err();
    assert!(dropped.detail.contains("drops it"));
    // A guard for another model does not apply.
    assert!(
        judge(
            "claude-other-m",
            Some("xhigh"),
            &rows(json!([row(
                "claude-other-m",
                None,
                fields(Some(true), Some(&["xhigh"]))
            )])),
            &guard
        )
        .is_ok()
    );
    // An unsupported level is not "selectable" for a guarded pair either.
    let unsupported = judge("claude-m", Some("none"), &report, &guard).unwrap_err();
    assert_eq!(unsupported.kind, RefusalKind::Unsupported);
    assert!(
        unsupported
            .detail
            .contains("selectable: low|medium|high|max)")
    );
}

#[test]
fn the_texts_name_the_cause_and_stay_within_their_limits() {
    let long_model = "claude-opus-5-5-with-a-very-long-suffix-20260101";
    let all = all_levels();
    let level = "medium";
    let guard = [ReportedNotCarried {
        model: "claude-m",
        level: "xhigh",
        sent_as: Some("a-12-chars-xx"),
    }];
    let refused = [
        judge("claude-m", Some("none-such"), &all, &[]).unwrap_err(),
        judge(long_model, Some(level), &EffortReport::NotReported, &[]).unwrap_err(),
        judge(
            long_model,
            Some(level),
            &rows(json!([row(long_model, None, fields(Some(true), None))])),
            &[],
        )
        .unwrap_err(),
    ];
    assert_eq!(refused[0].kind, RefusalKind::Unsupported);
    assert_eq!(refused[1].kind, RefusalKind::NoData);
    assert_eq!(refused[2].kind, RefusalKind::NoData);
    for text in refused.iter().map(|refused| &refused.detail) {
        assert!(text.starts_with("Claude Agent SDK backend: "), "{text}");
        assert!(text.contains("reasoning effort"), "{text}");
        assert!(
            text.chars().count() <= 420,
            "{} {text}",
            text.chars().count()
        );
    }
    let worst_guard = judge("claude-m", Some("xhigh"), &all, &guard).unwrap_err();
    assert!(
        worst_guard.detail.chars().count() <= 420,
        "{}",
        worst_guard.detail.chars().count()
    );
    let syntax = syntax_refusal(long_model, "a-twelve-chars-or-more");
    assert!(syntax.chars().count() <= 400, "{}", syntax.chars().count());
    assert!(syntax.contains("low|medium|high|xhigh|max"));
    // The three launch refusals are told apart by their text.
    let unsupported = judge("claude-m", Some("none"), &all, &[])
        .unwrap_err()
        .detail;
    assert!(unsupported.contains("is not supported by"));
    assert!(refused[1].detail.contains("gave no usable effort data"));
    assert!(worst_guard.detail.contains("(measured)"));
}

#[test]
fn what_to_do_next_separates_this_attempt_from_what_the_run_sent_before() {
    for text in [NOTHING_SENT, &syntax_refusal("m", "none")] {
        assert!(text.contains("This attempt sent nothing"));
        assert!(text.contains("never sent"));
        assert!(text.contains("start a new run"));
        assert!(!text.contains("first answers"));
    }
    assert!(NOTHING_SENT.chars().count() <= 240);
}

#[test]
fn a_session_whose_effort_is_fixed_says_so_without_promising_a_way_back() {
    let live = live_effort_fixed(Some("high"), Some("max"));
    assert!(live.starts_with("Claude Agent SDK backend: "));
    assert!(live.contains("\"max\" was asked"));
    assert!(live.contains("started with \"high\""));
    assert!(live.contains("nothing was sent"));
    assert!(live.contains("start a new run"));
    assert!(live_effort_fixed(None, Some("low")).contains("started with the SDK default"));
    assert!(live_effort_fixed(Some("low"), None).contains("the SDK default was asked"));
    let resumed = resumed_effort_fixed("run-1", Some("high"), Some("max"));
    assert!(resumed.contains("(\"max\") differs from \"high\""));
    assert!(resumed.contains("a session's effort is fixed"));
    for text in [&live, &resumed] {
        assert!(!text.contains("change it back"));
        assert!(!text.contains("revert"));
    }
}
