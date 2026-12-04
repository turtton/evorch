use super::*;
use storage::reminders::{REMINDER_MAX_DELAY_NS, REMINDER_MIN_DELAY_NS};

fn code(result: Result<i64, Refusal>) -> &'static str {
    result.expect_err("refused").code
}

#[test]
fn after_accepts_only_a_positive_integer_and_one_unit() {
    assert_eq!(parse_after("5m").unwrap(), REMINDER_MIN_DELAY_NS);
    assert_eq!(parse_after("90m").unwrap(), 90 * MINUTE_NS);
    assert_eq!(parse_after("24h").unwrap(), parse_after("1d").unwrap());
    assert_eq!(parse_after("180d").unwrap(), REMINDER_MAX_DELAY_NS);
    for text in [
        "",
        "m",
        "0m",
        "05m",
        "+5m",
        "-5m",
        "5",
        "5s",
        "5M",
        "5 m",
        " 5m",
        "5m ",
        "1.5h",
        "1h30m",
        "5mm",
        "٣m",
        "5\u{ff4d}",
    ] {
        assert_eq!(code(parse_after(text)), "invalid_after", "{text:?}");
    }
}

#[test]
fn after_overflow_is_a_range_error_not_a_panic() {
    for text in [
        "9223372036854775807d",
        "99999999999999999999d",
        "153722867280913h",
    ] {
        assert_eq!(code(parse_after(text)), "deadline_range", "{text}");
    }
}

#[test]
fn due_at_requires_an_offset_and_the_t_separator() {
    let utc = parse_due_at("2030-01-02T03:04:05Z").unwrap();
    assert_eq!(parse_due_at("2030-01-02T12:04:05+09:00").unwrap(), utc);
    assert_eq!(parse_due_at("2030-01-01T22:04:05-05:00").unwrap(), utc);
    assert_eq!(parse_due_at("2030-01-02t03:04:05z").unwrap(), utc);
    assert_eq!(
        parse_due_at("2030-01-02T03:04:05.250Z").unwrap(),
        utc + 250_000_000
    );
    for text in [
        "",
        "2030-01-02T03:04:05",
        "2030-01-02",
        "2030-01-02 03:04:05Z",
        "2030-01-02T03:04:05+0900",
        "2030-13-02T03:04:05Z",
        " 2030-01-02T03:04:05Z",
        "2030-01-02T03:04:05Z ",
        "2030-01-02T03:04:05\u{ff3a}",
    ] {
        assert_eq!(code(parse_due_at(text)), "invalid_due_at", "{text:?}");
    }
    assert_eq!(code(parse_due_at(&"2".repeat(65))), "invalid_due_at");
}

#[test]
fn times_are_reported_as_utc_rfc3339_that_due_at_accepts_back() {
    for ns in [0, 1_500_000_000, 1_900_000_000_123_456_789] {
        let text = iso(ns);
        assert!(text.ends_with('Z'), "{text}");
        assert_eq!(parse_due_at(&text).unwrap(), ns);
    }
}

#[test]
fn a_long_call_identity_keeps_the_creation_key_bounded_and_stable() {
    let run: RunId = "run-01m8x5znreqy0nyeesc6b08c0a".parse().unwrap();
    let short = creation_key(run, "call-1");
    assert_eq!(short, format!("{run}:call-1"));
    let long = "c".repeat(1_000);
    let key = creation_key(run, &long);
    assert!(key.len() <= 256);
    assert_eq!(key, creation_key(run, &long));
    assert_ne!(key, creation_key(run, &"c".repeat(999)));
}

#[test]
fn the_list_preview_is_cut_on_a_character_boundary() {
    assert_eq!(preview("short"), ("short".into(), false));
    let body = "あ".repeat(200);
    let (cut, truncated) = preview(&body);
    assert!(truncated);
    assert!(cut.len() <= PREVIEW_BYTES && body.starts_with(&cut));
    assert!(!preview(&"a".repeat(PREVIEW_BYTES)).1);
    assert!(preview(&"a".repeat(PREVIEW_BYTES + 1)).1);
}

#[test]
fn schemas_carry_no_thread_creator_run_or_permission_and_reject_unknown_fields() {
    for name in [SCHEDULE, LIST, CANCEL] {
        let spec = spec(name);
        assert_eq!(spec.name, name);
        assert_eq!(spec.input_schema["additionalProperties"], false, "{name}");
        let properties = spec.input_schema["properties"].as_object().unwrap();
        for hidden in [
            "project",
            "project_id",
            "thread",
            "thread_id",
            "creator",
            "role",
            "run",
            "run_id",
            "permission",
            "permissions",
            "sandbox_access",
            "justification",
        ] {
            assert!(!properties.contains_key(hidden), "{name} accepts {hidden}");
        }
    }
    let schedule = spec(SCHEDULE);
    let mut fields: Vec<_> = schedule.input_schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "after", "body", "count", "due_at", "repeat", "timezone", "until"
        ]
    );
    assert_eq!(schedule.input_schema["required"], json!(["body"]));
    assert_eq!(spec(LIST).input_schema["properties"], json!({}));
    assert_eq!(
        spec(CANCEL).input_schema["required"],
        json!(["reminder_id"])
    );
}

#[test]
fn the_three_tools_are_registered_together_in_a_fixed_order_after_the_goal_tools() {
    let position = |name: &str| crate::META_OPS.iter().position(|op| *op == name).unwrap();
    let review = position("submit_goal_review");
    assert_eq!(
        &crate::META_OPS[review + 1..review + 4],
        [SCHEDULE, LIST, CANCEL]
    );
}
