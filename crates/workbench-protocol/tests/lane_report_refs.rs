//! The artifact references of a lane's latest report on the wire: five kinds (the four a lane can
//! report and the plain text an earlier version stored), a count and a size that a reply cannot
//! exceed, and no kind a peer does not know.
use serde_json::{Value, json};
use workbench_protocol::namespaces::lanes::{
    LaneDetail, LaneReportRefView, MAX_LANE_REPORT_REF_BYTES, MAX_LANE_REPORT_REFS,
};

/// Each claim as a reply carries it: an artifact or pull request claim with its resolution.
fn wrapped(claims: &Value) -> Value {
    claims
        .as_array()
        .unwrap()
        .iter()
        .map(|claim| match claim["kind"].as_str() {
            Some("artifact" | "pull_request") => json!({
                "claim": claim,
                "resolution": {"state": "unavailable", "reason": "not_found"}
            }),
            _ => json!({"claim": claim}),
        })
        .collect()
}

fn detail(claims: Value) -> LaneDetail {
    serde_json::from_value(json!({
        "summary": {
            "lane_id": "lane-1", "thread_id": "thread-2", "lead_thread_id": "thread-1",
            "policy": "attached", "management_revision": "3", "brief_revision": "2",
            "objective_preview": "build the thing", "root_run": "run-9", "generation": "1",
            "start": "started", "last_activity_at": "1700000000000", "revision": "11"
        },
        "latest_report": {
            "seq": "4", "status": "ready", "summary": "done", "needs_human": false,
            "artifact_refs": wrapped(&claims),
            "management_revision": "3", "brief_revision": "1", "created_at": "1700000000001"
        },
        "delivery": {"held": false, "pending_count": 0},
        "attention": []
    }))
    .unwrap()
}

fn five() -> Value {
    json!([
        {"kind": "artifact", "id": "artifact-0123456789abcdef0123456789abcdef"},
        {"kind": "pull_request", "repo": "turtton/evorch", "number": "1930"},
        {"kind": "path", "path": "out/report.html"},
        {"kind": "url", "url": "https://example.test/pull/1"},
        {"kind": "text", "text": "artifact:one"}
    ])
}

#[test]
fn the_five_kinds_round_trip_with_the_number_as_a_wire_string() {
    let refs: Vec<LaneReportRefView> = serde_json::from_value(five()).unwrap();
    assert_eq!(refs.len(), 5);
    assert_eq!(
        refs[1],
        LaneReportRefView::PullRequest {
            repo: "turtton/evorch".into(),
            number: 1930
        }
    );
    assert_eq!(serde_json::to_value(&refs).unwrap(), five());
    assert!(detail(five()).validate().is_ok());
}

#[test]
fn a_kind_this_version_does_not_know_and_a_field_it_does_not_expect_are_refused() {
    for bad in [
        json!({"kind": "ftp", "url": "ftp://example.test"}),
        json!({"kind": "path", "path": "a", "extra": 1}),
        json!({"kind": "pull_request", "repo": "o/n", "number": 7}),
        json!({"kind": "path"}),
        json!("a plain string"),
    ] {
        assert!(
            serde_json::from_value::<LaneReportRefView>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_reply_with_too_many_or_oversized_or_empty_references_is_invalid() {
    let path = |text: &str| json!({"kind": "path", "path": text});
    let many = |n: usize| Value::Array(vec![path("a"); n]);
    assert!(detail(many(MAX_LANE_REPORT_REFS)).validate().is_ok());
    assert!(detail(many(MAX_LANE_REPORT_REFS + 1)).validate().is_err());
    let at_limit = "x".repeat(MAX_LANE_REPORT_REF_BYTES);
    assert!(detail(json!([path(&at_limit)])).validate().is_ok());
    assert!(
        detail(json!([path(&format!("{at_limit}x"))]))
            .validate()
            .is_err()
    );
    assert!(detail(json!([path("")])).validate().is_err());
}
