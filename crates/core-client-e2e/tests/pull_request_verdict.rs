//! The GUI's verdict over check labels must be the runtime's verdict over the stored facts: the
//! GUI cannot import the runtime, so the two are compared here, where both are available.
use gui::pull_request_checks::{CheckRow, Verdict, verdict_of_labels};
use runtime::pull_requests::diff::{ChecksVerdict, checks_verdict};

// The check labels the facts carry: every status, and every conclusion or none.
const STATUSES: [&str; 3] = ["queued", "in_progress", "completed"];
const CONCLUSIONS: [Option<&str>; 11] = [
    None,
    Some("success"),
    Some("failure"),
    Some("neutral"),
    Some("cancelled"),
    Some("skipped"),
    Some("timed_out"),
    Some("action_required"),
    Some("stale"),
    Some("startup_failure"),
    Some("other"),
];

type Labels = (&'static str, Option<&'static str>);

fn check_lists() -> Vec<Vec<Labels>> {
    let singles: Vec<Labels> = STATUSES
        .iter()
        .flat_map(|status| {
            CONCLUSIONS
                .iter()
                .map(move |conclusion| (*status, *conclusion))
        })
        .collect();
    let mut lists = vec![Vec::new()];
    for a in &singles {
        lists.push(vec![*a]);
        for b in &singles {
            lists.push(vec![*a, *b]);
        }
    }
    for a in &singles {
        for b in singles.iter().step_by(3) {
            for c in singles.iter().step_by(5) {
                lists.push(vec![*a, *b, *c]);
            }
        }
    }
    lists
}

// Given: every combination of check status, conclusion (stale and other included) and a
// complete or partial list, as the facts carry them
// When: the runtime decides the verdict over the stored facts and the GUI over their labels
// Then: both give the same verdict for each of them, so the bar never says what the core does not
//
// The rows are built from the parsed facts the way the host does it (`as_str()` of the status and
// the conclusion), not from the strings the facts were written with.
#[test]
fn the_verdict_over_labels_is_the_runtimes_verdict_for_every_state_conclusion_and_completeness() {
    for checks in check_lists() {
        for complete in [true, false] {
            let facts = serde_json::json!({
                "state": "open",
                "base_branch": "main",
                "head_repository": null,
                "head_branch": "feature",
                "head_sha": "abc",
                "checks": checks.iter().map(|(status, conclusion)| serde_json::json!({
                    "provider_id": "c",
                    "kind": "check_run",
                    "name": "c",
                    "status": status,
                    "conclusion": conclusion,
                    "head_sha": "abc",
                })).collect::<Vec<_>>(),
                "checks_complete": complete,
                "review_decision": "none",
            });
            let facts = serde_json::from_value(facts).unwrap();
            let expected = match checks_verdict(&facts) {
                ChecksVerdict::Unknown => Verdict::Unknown,
                ChecksVerdict::Pending => Verdict::Pending,
                ChecksVerdict::Failing => Verdict::Failing,
                ChecksVerdict::Passing => Verdict::Passing,
                ChecksVerdict::Unsettled => Verdict::Unsettled,
            };
            let rows: Vec<CheckRow<'_>> = facts
                .checks
                .iter()
                .map(|check| CheckRow {
                    name: &check.name,
                    status: check.status.as_str(),
                    conclusion: check.conclusion.map(|conclusion| conclusion.as_str()),
                })
                .collect();
            assert_eq!(
                verdict_of_labels(&rows, complete),
                expected,
                "{checks:?} complete={complete}"
            );
        }
    }
}
