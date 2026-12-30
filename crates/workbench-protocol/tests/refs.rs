//! The resolved references of a lane report on the wire: which resolution a claim may carry, what
//! is refused, and that the largest reply still fits one frame.
use serde_json::{Value, json};
use workbench_protocol::handshake::WireLimits;
use workbench_protocol::limits::{
    DEFAULT_FRAME_BYTES, MAX_ID_BYTES, MAX_NAME_BYTES, MAX_QUESTION_CONTEXT_REPORTS,
    MAX_TITLE_BYTES,
};
use workbench_protocol::namespaces::QuestionsReply;
use workbench_protocol::namespaces::lanes::{MAX_LANE_REPORT_REF_BYTES, MAX_LANE_REPORT_REFS};
use workbench_protocol::views::{QuestionContextReport, QuestionGroupContextView};
use workbench_protocol::{MAX_REF_LABEL_BYTES, ReportRefView};

const ARTIFACT: &str = "artifact-0123456789abcdef0123456789abcdef";
const REASONS: [&str; 5] = [
    "not_found",
    "unlinked",
    "denied",
    "unverified",
    "unreadable",
];

fn artifact_claim() -> Value {
    json!({"kind": "artifact", "id": ARTIFACT})
}

fn pull_request_claim() -> Value {
    json!({"kind": "pull_request", "repo": "Owner/Repo", "number": "7"})
}

fn metadata(id: &str) -> Value {
    json!({"state": "artifact", "metadata": {
        "reference": {"project": "p", "thread": "t", "artifact_id": id, "digest": "a".repeat(64)},
        "title": "shot.png", "media_type": "image/png", "byte_len": 7
    }})
}

fn card() -> Value {
    json!({"state": "pull_request", "card": {
        "pull_request": {"provider": "github", "host": "github.com",
            "repository": "owner/repo", "number": "7"},
        "link_revision": "3", "title": "a change", "head_branch": "feature",
        "base_branch": "main", "state": "open", "review": "approved", "checks": "passing",
        "fetch_failed": true,
        "diff_totals": {"state": "counts", "changed_files": 12, "additions": 340, "deletions": 56}
    }})
}

fn unfetched_card() -> Value {
    json!({"state": "pull_request", "card": {
        "pull_request": {"provider": "github", "host": "github.com",
            "repository": "owner/repo", "number": "7"},
        "link_revision": "3"
    }})
}

fn unavailable(reason: &str) -> Value {
    json!({"state": "unavailable", "reason": reason})
}

fn resolved(claim: Value, resolution: Value) -> Value {
    json!({"claim": claim, "resolution": resolution})
}

fn report(refs: Value, unreadable: u32) -> Value {
    let mut report = json!({
        "lane_thread": "thread-2", "seq": "4", "placement": "before", "explicit": false,
        "summary": "done", "created_at": "1700000000001", "refs": refs
    });
    if unreadable > 0 {
        report["unreadable_refs"] = unreadable.into();
    }
    report
}

fn context(refs: Value, unreadable: u32) -> QuestionGroupContextView {
    serde_json::from_value(json!({"group": "qgroup-1", "reports": [report(refs, unreadable)]}))
        .unwrap()
}

fn valid(refs: Value) -> bool {
    context(refs, 0).validate().is_ok()
}

#[test]
fn every_resolution_and_reason_round_trips_and_an_absent_count_stays_absent() {
    let mut refs = vec![
        resolved(artifact_claim(), metadata(ARTIFACT)),
        resolved(pull_request_claim(), card()),
        resolved(pull_request_claim(), unfetched_card()),
        json!({"claim": {"kind": "path", "path": "out/report.html"}}),
    ];
    refs.extend(REASONS.map(|reason| resolved(artifact_claim(), unavailable(reason))));
    refs.extend(REASONS.map(|reason| resolved(pull_request_claim(), unavailable(reason))));
    for chunk in refs.chunks(MAX_LANE_REPORT_REFS) {
        let wire = Value::Array(chunk.to_vec());
        let parsed: Vec<ReportRefView> = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
        assert!(valid(wire));
    }
    let without = serde_json::to_value(context(json!([]), 0)).unwrap();
    assert!(without["reports"][0].get("unreadable_refs").is_none());
    assert!(without["reports"][0].get("refs").is_none());
    let with = serde_json::to_value(context(json!([]), 2)).unwrap();
    assert_eq!(with["reports"][0]["unreadable_refs"], 2);
}

#[test]
fn a_resolution_that_does_not_fit_its_claim_is_refused() {
    let other = "artifact-ffffffffffffffffffffffffffffffff";
    let altered = |pointer: &str, value: &str| {
        let mut card = card();
        *card.pointer_mut(pointer).unwrap() = value.into();
        resolved(pull_request_claim(), card)
    };
    let long = "x".repeat(MAX_REF_LABEL_BYTES + 1);
    let refused = [
        resolved(
            json!({"kind": "path", "path": "a"}),
            unavailable("not_found"),
        ),
        resolved(json!({"kind": "url", "url": "a"}), unavailable("not_found")),
        resolved(
            json!({"kind": "text", "text": "a"}),
            unavailable("not_found"),
        ),
        json!({"claim": artifact_claim()}),
        json!({"claim": pull_request_claim()}),
        resolved(artifact_claim(), card()),
        resolved(pull_request_claim(), metadata(ARTIFACT)),
        resolved(artifact_claim(), metadata(other)),
        altered("/card/pull_request/repository", "owner/other"),
        altered("/card/pull_request/provider", "gitlab"),
        altered("/card/pull_request/host", "example.test"),
        altered("/card/pull_request/number", "8"),
        altered("/card/title", &long),
        altered("/card/head_branch", &long),
        altered("/card/base_branch", "a\nb"),
    ];
    for bad in refused {
        assert!(!valid(json!([bad])), "{bad}");
    }
    let path = json!({"claim": {"kind": "path", "path": "a"}});
    let many = |n: usize| Value::Array(vec![path.clone(); n]);
    assert!(valid(many(MAX_LANE_REPORT_REFS)));
    assert!(!valid(many(MAX_LANE_REPORT_REFS + 1)));
    assert!(context(many(5), 3).validate().is_ok());
    assert!(context(many(6), 3).validate().is_err());
}

#[test]
fn card_diff_totals_round_trip_and_refuse_unknown_fields_in_either_state() {
    let with = |totals: Value| {
        let mut reference = resolved(pull_request_claim(), card());
        reference["resolution"]["card"]["diff_totals"] = totals;
        reference
    };
    let counts = json!({"state": "counts", "changed_files": 12, "additions": 340, "deletions": 56});
    for totals in [counts.clone(), json!({"state": "unreadable"})] {
        let wire = with(totals);
        let parsed: ReportRefView = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
    }

    let mut extra = counts;
    extra["files"] = json!(["a.rs"]);
    let mut unknown_card_field = resolved(pull_request_claim(), card());
    unknown_card_field["resolution"]["card"]["files"] = json!(1);
    for refused in [
        with(json!({"state": "unreadable", "additions": 123})),
        with(extra),
        with(json!({"state": "unknown"})),
        unknown_card_field,
    ] {
        assert!(
            serde_json::from_value::<ReportRefView>(refused.clone()).is_err(),
            "{refused}"
        );
    }
}

#[test]
fn the_largest_question_context_fits_one_frame() {
    // Quotes and backslashes double in JSON; they are what a label may hold at its worst.
    let worst = |bytes: usize| "\"\\".repeat(bytes / 2);
    let id = worst(MAX_ID_BYTES);
    let artifact = json!({
        "claim": artifact_claim(),
        "resolution": {"state": "artifact", "metadata": {
            "reference": {"project": id, "thread": id, "artifact_id": ARTIFACT,
                "digest": "a".repeat(64)},
            "title": worst(1024), "media_type": worst(128), "byte_len": u64::MAX
        }}
    });
    let repository = format!("o/{}", "r".repeat(100));
    let pull_request = json!({
        "claim": {"kind": "pull_request",
            "repo": format!("{repository:<width$}", width = MAX_LANE_REPORT_REF_BYTES),
            "number": "4294967295"},
        "resolution": {"state": "pull_request", "card": {
            "pull_request": {"provider": "github", "host": "github.com",
                "repository": repository, "number": "4294967295"},
            "link_revision": u64::MAX.to_string(),
            "title": worst(MAX_REF_LABEL_BYTES), "head_branch": worst(MAX_REF_LABEL_BYTES),
            "base_branch": worst(MAX_REF_LABEL_BYTES), "state": "merged",
            "review": "changes_requested", "checks": "unsettled", "fetch_failed": true,
            "diff_totals": {"state": "counts", "changed_files": u32::MAX,
                "additions": u32::MAX, "deletions": u32::MAX}
        }}
    });
    assert!(repository.len() <= MAX_NAME_BYTES);
    for reference in [artifact, pull_request] {
        let mut one = report(Value::Array(vec![reference; MAX_LANE_REPORT_REFS]), 0);
        one["summary"] = worst(MAX_TITLE_BYTES).into();
        one["lane_thread"] = id.clone().into();
        let report: QuestionContextReport = serde_json::from_value(one).unwrap();
        let reply = QuestionsReply::GroupContext(QuestionGroupContextView {
            group: serde_json::from_value(id.clone().into()).unwrap(),
            reports: vec![report; MAX_QUESTION_CONTEXT_REPORTS],
            unreadable_reports: u32::MAX,
            refs: Vec::new(),
            unreadable_refs: 0,
            wake: None,
        });
        reply.validate(&WireLimits::default()).unwrap();
        let size = serde_json::to_vec(&reply).unwrap().len();
        assert!(size < DEFAULT_FRAME_BYTES as usize - 1024, "{size}");
    }
}
