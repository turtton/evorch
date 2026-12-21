//! The verdict line grammar and the set selection of `final_reviews`.

use super::*;
use crate::{ReviewBasis, RunId};
use config::ChainEntryConfig;

const REPO: &str = "turtton/evorch";
const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn line(repo: &str, number: &str, sha: &str, declared: &str, verdict: &str) -> String {
    format!("EVORCH_PR_REVIEW_V1 {repo} {number} {sha} {declared} {verdict}")
}

fn target() -> Target {
    Target {
        repo: repo_parts(REPO).unwrap(),
        number: 12,
        head: head_sha(SHA_A).unwrap(),
    }
}

fn basis(worker: RunId) -> ReviewBasis {
    ReviewBasis {
        worker,
        models: vec![ChainEntryConfig::route("reviewer")],
    }
}

fn source(reviewer: u64, worker: u64, output: String) -> FinalReviewSource {
    FinalReviewSource {
        reviewer: RunId::new(reviewer),
        worker: RunId::new(worker),
        basis: basis(RunId::new(worker)),
        kind: OutputKind::Completed,
        generation: 1,
        output,
    }
}

#[test]
fn a_standalone_line_with_a_blank_line_before_it_is_read() {
    let text = format!(
        "Reviewed the diff.\n\n{}\n",
        line(REPO, "12", SHA_A, "PRIMARY", "APPROVE")
    );
    let parsed = parse(&text).expect("valid line");
    assert_eq!(parsed.repo, REPO);
    assert_eq!(parsed.number, 12);
    assert_eq!(parsed.declared, DeclaredRole::Primary);
    assert_eq!(parsed.verdict, Verdict::Approve);
    // A lone answer needs no blank line; CRLF and a trailing newline are accepted.
    let lone = line(REPO, "12", SHA_A, "B", "REQUEST_CHANGES");
    assert!(parse(&lone).is_some());
    let crlf = format!("Reviewed.\r\n\r\n{}\r\n", lone);
    assert_eq!(parse(&crlf).unwrap().declared, DeclaredRole::B);
    assert_eq!(parse(&crlf).unwrap().verdict, Verdict::RequestChanges);
}

#[test]
fn a_line_inside_quotes_code_or_decoration_is_refused() {
    let body = line(REPO, "12", SHA_A, "PRIMARY", "APPROVE");
    for text in [
        format!("> {body}\n"),
        format!("> {body}"),
        format!("```\n{body}\n```\n"),
        format!("```\n{body}\n"),
        format!("    {body}\n"),
        format!("  {body}\n"),
        format!("**{body}**\n"),
        format!("Reviewed.\n{body}\n"),
        format!("Reviewed.\n\n{body} extra\n"),
        format!("{body}\n\nmore text\n"),
        format!("{body}\n{body}\n"),
        format!("{body}\r"),
        format!("{body}\n \n"),
        format!("prefix {body}\n"),
        format!("{body}\n\n"),
        format!("- {body}\n"),
        format!("# {body}\n"),
    ] {
        assert!(parse(&text).is_none(), "{text:?}");
    }
}

#[test]
fn each_field_is_checked_separately() {
    let body = line(REPO, "12", SHA_A, "PRIMARY", "APPROVE");
    for (old, new) in [
        ("EVORCH_PR_REVIEW_V1", "EVORCH_PR_REVIEW_V2"),
        ("PRIMARY", "PRIMARY2"),
        ("PRIMARY", "B2"),
        ("APPROVE", "APPROVE "),
        ("APPROVE", "LGTM"),
        (REPO, "turtton/evorch/extra"),
        (REPO, "turtton"),
        (REPO, "-turtton/evorch"),
        (REPO, "turtton//evorch"),
        (REPO, "turtton/ev orch"),
        ("12", "012"),
        ("12", "0"),
        ("12", "12345678901"),
        ("12", "x"),
        (SHA_A, &SHA_A[..39]),
        (SHA_A, &format!("{SHA_A}z")),
        ("PRIMARY APPROVE", "PRIMARY  APPROVE"),
        ("PRIMARY APPROVE", "PRIMARY APPROVE x"),
    ] {
        let text = body.replacen(old, new, 1);
        if text == body {
            continue;
        }
        assert!(parse(&text).is_none(), "{text:?}");
    }
    assert!(parse(&line(REPO, "12", SHA_A, "PRIMARY_WITH_B", "APPROVE")).is_some());
    let long_repo = format!("{}/{}", "a".repeat(200), "b".repeat(56));
    assert!(parse(&line(&long_repo, "12", SHA_A, "PRIMARY", "APPROVE")).is_none());
    let max_repo = format!("{}/{}", "a".repeat(200), "b".repeat(55));
    assert_eq!(max_repo.len(), MAX_REPO_BYTES);
    assert!(parse(&line(&max_repo, "12", SHA_A, "PRIMARY", "APPROVE")).is_some());
}

#[test]
fn the_selection_keeps_primary_or_primary_with_b_approvals_and_shows_all_request_changes() {
    let parent = RunId::new(1);
    let approve = line(REPO, "12", SHA_A, "PRIMARY", "APPROVE");
    let b_approve = line(REPO, "12", SHA_A, "B", "APPROVE");
    let primary_with_b = line(REPO, "12", SHA_A, "PRIMARY_WITH_B", "APPROVE");

    // A lone PRIMARY is one entry.
    let set = select(parent, "t", &target(), vec![source(3, 2, approve.clone())]).unwrap();
    assert_eq!(set.item.reviews.len(), 1);
    // PRIMARY + B of the same basis are both shown.
    let mut b_same_basis = source(4, 2, b_approve.clone());
    b_same_basis.basis = basis(RunId::new(2));
    let set = select(
        parent,
        "t",
        &target(),
        vec![source(3, 2, approve.clone()), b_same_basis.clone()],
    )
    .unwrap();
    assert_eq!(set.item.reviews.len(), 2);
    assert_eq!(set.item.reviews[0].reviewer, "run-3");
    assert_eq!(set.item.reviews[1].reviewer, "run-4");
    // PRIMARY_WITH_B alone is one entry; B alone presents nothing.
    assert_eq!(
        select(
            parent,
            "t",
            &target(),
            vec![source(3, 2, primary_with_b.clone())]
        )
        .unwrap()
        .item
        .reviews
        .len(),
        1
    );
    assert!(
        select(
            parent,
            "t",
            &target(),
            vec![source(4, 2, b_approve.clone())]
        )
        .is_none()
    );
    // A conflicting basis among approvals presents nothing.
    let mut other_basis = source(4, 2, b_approve.clone());
    other_basis.basis = basis(RunId::new(9));
    assert!(
        select(
            parent,
            "t",
            &target(),
            vec![source(3, 2, approve.clone()), other_basis]
        )
        .is_none()
    );
    // Any request for changes in the matching set is shown, even from another basis or B.
    let request = line(REPO, "12", SHA_A, "B", "REQUEST_CHANGES");
    let mut other = source(5, 2, request.clone());
    other.basis = basis(RunId::new(9));
    let set = select(
        parent,
        "t",
        &target(),
        vec![source(3, 2, approve.clone()), other],
    )
    .unwrap();
    assert_eq!(set.item.reviews.len(), 1);
    assert_eq!(set.item.reviews[0].verdict, "REQUEST_CHANGES");
    assert_eq!(set.item.reviews[0].declared, "B");
    // Another head or repository is not part of the set; with no match nothing is presented.
    let other_head = line(REPO, "12", SHA_B, "PRIMARY", "APPROVE");
    assert!(select(parent, "t", &target(), vec![source(3, 2, other_head)]).is_none());
    let other_repo = line("other/repo", "12", SHA_A, "PRIMARY", "APPROVE");
    assert!(select(parent, "t", &target(), vec![source(3, 2, other_repo)]).is_none());
    // An unreadable candidate leaves the target unknown: no approval is taken from the rest.
    assert!(
        select(
            parent,
            "t",
            &target(),
            vec![
                source(3, 2, approve.clone()),
                source(4, 2, "no line".into())
            ]
        )
        .is_none()
    );
    assert!(
        select(
            parent,
            "t",
            &target(),
            vec![source(3, 2, approve), source(4, 2, request)]
        )
        .is_some(),
        "a matching request is shown"
    );
}

#[test]
fn the_selection_never_carries_output_text_or_bodies() {
    let parent = RunId::new(1);
    let secret = "FINDING-NEEDLE-body text";
    let text = format!(
        "{secret}\n\n{}\n",
        line(REPO, "12", SHA_A, "PRIMARY", "APPROVE")
    );
    let set = select(parent, "t", &target(), vec![source(3, 2, text)]).unwrap();
    let json = serde_json::to_string(&set.item).unwrap();
    assert!(!json.contains(secret), "{json}");
    assert_eq!(
        serde_json::to_value(&set.item).unwrap(),
        serde_json::json!({
            "source": SOURCE,
            "repo": REPO,
            "pull_request": 12,
            "head_sha": SHA_A,
            "reviews": [{
                "worker": "run-2",
                "reviewer": "run-3",
                "declared": "PRIMARY",
                "verdict": "APPROVE",
            }],
        })
    );
}
