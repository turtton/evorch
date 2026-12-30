//! The references of a question group and the links between replaced groups on the wire: which
//! resolution a claim may carry, what is refused, and that the largest reply still fits one frame.
use serde_json::{Value, json};
use workbench_protocol::handshake::WireLimits;
use workbench_protocol::limits::{
    DEFAULT_FRAME_BYTES, MAX_ID_BYTES, MAX_QUESTION_CONTEXT_REPORTS, MAX_TITLE_BYTES,
};
use workbench_protocol::namespaces::QuestionsReply;
use workbench_protocol::namespaces::lanes::{MAX_LANE_REPORT_REF_BYTES, MAX_LANE_REPORT_REFS};
use workbench_protocol::views::{QuestionContextReport, QuestionGroupContextView, QuestionView};
use workbench_protocol::{MAX_QUESTION_REFS, MAX_REF_LABEL_BYTES, QuestionRefView, ReportRefView};

const ARTIFACT: &str = "artifact-0123456789abcdef0123456789abcdef";

fn metadata(id: &str) -> Value {
    json!({"state": "artifact", "metadata": {
        "reference": {"project": "p", "thread": "t", "artifact_id": id, "digest": "a".repeat(64)},
        "title": "shot.png", "media_type": "image/png", "byte_len": 7
    }})
}

fn card(number: u64) -> Value {
    json!({"state": "pull_request", "card": {
        "pull_request": {"provider": "github", "host": "github.com",
            "repository": "owner/repo", "number": number.to_string()},
        "link_revision": "3", "title": "a change"
    }})
}

fn lane_report(summary: &str) -> Value {
    json!({"state": "lane_report", "lane_thread": "thread-2", "status": "ready",
        "summary": summary, "created_at": "1700000000001"})
}

fn plan_task(title: &str) -> Value {
    json!({"state": "plan_task", "title": title, "status": "in_progress"})
}

fn run() -> Value {
    json!({"state": "run", "thread": "thread-2"})
}

fn unavailable() -> Value {
    json!({"state": "unavailable", "reason": "not_found"})
}

/// Each kind of claim with the resolution that answers it.
fn matching() -> [(Value, Value); 5] {
    [
        (
            json!({"kind": "lane_report", "lane_id": "lane-1", "seq": "4"}),
            lane_report("done"),
        ),
        (
            json!({"kind": "artifact", "id": ARTIFACT}),
            metadata(ARTIFACT),
        ),
        (
            json!({"kind": "pull_request", "repo": "Owner/Repo", "number": "7"}),
            card(7),
        ),
        (
            json!({"kind": "plan_task", "task_id": "task-1"}),
            plan_task("implement"),
        ),
        (json!({"kind": "run", "run": "run-1"}), run()),
    ]
}

fn reference(claim: &Value, resolution: &Value) -> Value {
    json!({"claim": claim, "origin": "lead", "resolution": resolution})
}

fn context(refs: Vec<Value>, unreadable: u32) -> QuestionGroupContextView {
    let mut view = json!({"group": "qgroup-1", "reports": [], "refs": refs});
    if unreadable > 0 {
        view["unreadable_refs"] = unreadable.into();
    }
    serde_json::from_value(view).unwrap()
}

fn valid(reference: Value) -> bool {
    context(vec![reference], 0).validate().is_ok()
}

#[test]
fn every_claim_and_resolution_round_trips() {
    let mut refs: Vec<Value> = matching()
        .iter()
        .map(|(claim, resolution)| reference(claim, resolution))
        .collect();
    let [report, .., task_claim, _] = matching();
    refs.push(reference(&report.0, &unavailable()));
    refs.push(reference(
        &task_claim.0,
        &json!({"state": "plan_task", "title": "no status"}),
    ));
    let view = context(refs.clone(), 1);
    view.validate().unwrap();
    let written = serde_json::to_value(&view).unwrap();
    assert_eq!(written["refs"], Value::Array(refs));
    assert_eq!(written["unreadable_refs"], 1);

    let empty = serde_json::to_value(context(Vec::new(), 0)).unwrap();
    assert_eq!(empty, json!({"group": "qgroup-1", "reports": []}));
}

#[test]
fn a_resolution_of_another_kind_or_of_another_target_is_refused() {
    let cases = matching();
    for (at, (claim, _)) in cases.iter().enumerate() {
        for (other, (_, resolution)) in cases.iter().enumerate() {
            assert_eq!(
                valid(reference(claim, resolution)),
                at == other,
                "{claim} answered by {resolution}"
            );
        }
        assert!(valid(reference(claim, &unavailable())), "{claim}");
    }
    let artifact = &cases[1].0;
    let other = "artifact-ffffffffffffffffffffffffffffffff";
    assert!(!valid(reference(artifact, &metadata(other))));
    assert!(!valid(reference(&cases[2].0, &card(8))));
}

#[test]
fn resolved_text_is_bounded_and_a_title_is_one_line() {
    let [report, _, _, task, _] = matching();
    let long = "a".repeat(MAX_REF_LABEL_BYTES + 1);
    assert!(valid(reference(
        &task.0,
        &plan_task(&long[..MAX_REF_LABEL_BYTES])
    )));
    assert!(!valid(reference(&task.0, &plan_task(&long))));
    assert!(!valid(reference(&task.0, &plan_task("a\nb"))));
    let summary = "a".repeat(MAX_TITLE_BYTES + 1);
    assert!(valid(reference(
        &report.0,
        &lane_report(&summary[..MAX_TITLE_BYTES])
    )));
    assert!(!valid(reference(&report.0, &lane_report(&summary))));
}

#[test]
fn a_malformed_claim_is_refused_even_when_nothing_resolved() {
    for claim in [
        json!({"kind": "lane_report", "lane_id": "", "seq": "1"}),
        json!({"kind": "lane_report", "lane_id": "l".repeat(129), "seq": "1"}),
        json!({"kind": "lane_report", "lane_id": "lané", "seq": "1"}),
        json!({"kind": "lane_report", "lane_id": "lane-1", "seq": "0"}),
        json!({"kind": "artifact", "id": "artifact-1"}),
        json!({"kind": "pull_request", "repo": "owner", "number": "1"}),
        json!({"kind": "pull_request", "repo": "owner/a/b", "number": "1"}),
        json!({"kind": "pull_request", "repo": "owner/repo", "number": "0"}),
        json!({"kind": "plan_task", "task_id": ""}),
        json!({"kind": "plan_task", "task_id": "a task"}),
        json!({"kind": "plan_task", "task_id": "t".repeat(257)}),
    ] {
        assert!(!valid(reference(&claim, &unavailable())), "{claim}");
    }
}

#[test]
fn shown_and_unreadable_references_stay_within_one_group() {
    let [report, ..] = matching();
    let one = reference(&report.0, &report.1);
    let holds = |shown: usize, unreadable: u32| {
        context(vec![one.clone(); shown], unreadable)
            .validate()
            .is_ok()
    };
    assert!(holds(MAX_QUESTION_REFS, 0));
    assert!(holds(5, 3));
    assert!(!holds(MAX_QUESTION_REFS + 1, 0));
    assert!(!holds(6, 3));
}

#[test]
fn a_report_reference_never_resolves_to_a_question_resolution() {
    for resolution in [lane_report("done"), plan_task("implement"), run()] {
        let reference: ReportRefView = serde_json::from_value(
            json!({"claim": {"kind": "artifact", "id": ARTIFACT}, "resolution": resolution}),
        )
        .unwrap();
        assert!(reference.validate().is_err(), "{reference:?}");
    }
}

fn question(group: Value, cancelled: bool, answered: bool) -> QuestionView {
    let mut view = json!({
        "id": "q-1", "blocking": false, "body": "Which?", "heading": "Scope", "options": [],
        "group": group, "management_revision": "0", "routing_revision": "0", "revision": "0",
        "sequence": "1", "target": {"type": "user"}, "cancelled": cancelled,
        "raised_by": {"actor": "agent", "agent_run_id": "run-1", "surface": "none"},
        "requester": {"root_run": "run-1", "run": "run-1", "thread": "thr-1"}
    });
    if answered {
        view["answer"] = json!({"text": "yes"});
    }
    serde_json::from_value(view).unwrap()
}

fn group() -> Value {
    json!({"id": "qgroup-2", "title": "Release", "index": 0, "size": 1})
}

#[test]
fn only_a_closed_question_is_superseded_and_no_group_replaces_itself() {
    let mut superseded = group();
    superseded["superseded_by"] = "qgroup-3".into();
    let view = question(superseded.clone(), true, false);
    view.validate().unwrap();
    assert_eq!(
        serde_json::to_value(&view).unwrap()["group"]["superseded_by"],
        "qgroup-3"
    );
    assert!(
        question(superseded.clone(), false, false)
            .validate()
            .is_err()
    );
    assert!(question(superseded, false, true).validate().is_err());

    let mut replacing = group();
    replacing["replaces"] = json!({"group": "qgroup-1", "asked_at": "1700000000000"});
    let view = question(replacing.clone(), false, false);
    view.validate().unwrap();
    assert_eq!(
        serde_json::to_value(&view).unwrap()["group"]["replaces"],
        replacing["replaces"]
    );
    replacing["replaces"]["group"] = "qgroup-2".into();
    assert!(question(replacing, false, false).validate().is_err());
}

#[test]
fn the_largest_context_with_group_and_report_references_fits_one_frame() {
    let worst = |bytes: usize| "\"".repeat(bytes);
    let id = worst(MAX_ID_BYTES);
    let repository = format!("o/{}", "r".repeat(100));
    let pull_request = json!({"state": "pull_request", "card": {
        "pull_request": {"provider": "github", "host": "github.com",
            "repository": repository, "number": "4294967295"},
        "link_revision": u64::MAX.to_string(),
        "title": worst(MAX_REF_LABEL_BYTES), "head_branch": worst(MAX_REF_LABEL_BYTES),
        "base_branch": worst(MAX_REF_LABEL_BYTES), "state": "merged",
        "review": "changes_requested", "checks": "unsettled", "fetch_failed": true
    }});
    let artifact = json!({"state": "artifact", "metadata": {
        "reference": {"project": id, "thread": id, "artifact_id": ARTIFACT,
            "digest": "a".repeat(64)},
        "title": worst(1024), "media_type": worst(128), "byte_len": u64::MAX
    }});
    // A summary may hold control characters, each six bytes once escaped.
    let report_resolution = json!({"state": "lane_report", "lane_thread": id,
        "status": "waiting", "summary": "\u{1}".repeat(MAX_TITLE_BYTES),
        "created_at": u64::MAX.to_string()});
    let group_refs = [
        reference(&json!({"kind": "artifact", "id": ARTIFACT}), &artifact),
        reference(
            &json!({"kind": "lane_report", "lane_id": "l".repeat(128),
                "seq": u64::MAX.to_string()}),
            &report_resolution,
        ),
    ];
    let report_ref = json!({
        "claim": {"kind": "pull_request",
            "repo": format!("{repository:<width$}", width = MAX_LANE_REPORT_REF_BYTES),
            "number": "4294967295"},
        "resolution": pull_request
    });
    let report: QuestionContextReport = serde_json::from_value(json!({
        "lane_thread": id, "seq": u64::MAX.to_string(), "placement": "before", "explicit": false,
        "summary": worst(MAX_TITLE_BYTES), "created_at": "1700000000001",
        "refs": vec![report_ref; MAX_LANE_REPORT_REFS]
    }))
    .unwrap();
    for group_ref in group_refs {
        let group_ref: QuestionRefView = serde_json::from_value(group_ref).unwrap();
        let reply = QuestionsReply::GroupContext(QuestionGroupContextView {
            group: serde_json::from_value(id.clone().into()).unwrap(),
            reports: vec![report.clone(); MAX_QUESTION_CONTEXT_REPORTS],
            unreadable_reports: u32::MAX,
            refs: vec![group_ref; MAX_QUESTION_REFS],
            unreadable_refs: 0,
        });
        reply.validate(&WireLimits::default()).unwrap();
        let size = serde_json::to_vec(&reply).unwrap().len();
        assert!(size < DEFAULT_FRAME_BYTES as usize - 1024, "{size}");
    }
}
