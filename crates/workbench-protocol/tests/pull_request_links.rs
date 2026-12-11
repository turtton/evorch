//! The wire contract of a thread with several linked pull requests (protocol v35).

mod common;

#[allow(unused_imports)]
use common::*;

use common::areas::pull_requests::thread_view as sample_thread_view;
use workbench_protocol::framing::encode_frame;
use workbench_protocol::limits::*;
use workbench_protocol::namespaces::pull_requests::*;
use workbench_protocol::validation::ValidationError;
use workbench_protocol::wire::{Revision, UnixMillis};

fn quotes(bytes: usize) -> String {
    // A quote escapes to two bytes: the worst case the line rules allow.
    "\"".repeat(bytes)
}

fn worst_reference(number: u64) -> PullRequestRef {
    PullRequestRef {
        provider: quotes(MAX_PROVIDER_BYTES),
        host: quotes(MAX_HOST_BYTES),
        repository: quotes(MAX_NAME_BYTES),
        number,
    }
}

fn worst_view() -> ThreadPullRequest {
    let mut view = sample_thread_view();
    view.links = (0..MAX_LINKS as u64)
        .map(|n| LinkSummary {
            link: LinkView {
                pull_request: worst_reference(u64::MAX - n),
                link_revision: Revision(u64::MAX - n),
                origin: LinkOrigin::Inherited,
                linked_at: UnixMillis(u64::MAX),
            },
            title: Some(quotes(MAX_SUMMARY_TITLE_BYTES)),
            state: Some(PullRequestState::Open),
            fetch_failed: true,
            checks: Some(ChecksVerdict::Unsettled),
            unreadable: true,
        })
        .collect();
    view.omitted_links = u32::MAX;
    let focus = view.focus.as_mut().unwrap();
    focus.link_revision = view.links[0].link.link_revision;
    let snapshot = focus.snapshot.as_mut().unwrap();
    snapshot.title = Some(quotes(MAX_LABEL_BYTES));
    snapshot.body = Some("\"".repeat(MAX_BODY_BYTES));
    let facts = snapshot.facts.as_mut().unwrap();
    facts.base_branch = quotes(MAX_LABEL_BYTES);
    facts.head_branch = quotes(MAX_LABEL_BYTES);
    facts.head_sha = quotes(MAX_HEAD_BYTES);
    facts.checks = (0..MAX_CHECKS)
        .map(|_| CheckView {
            name: quotes(MAX_LABEL_BYTES),
            kind: "check_run".into(),
            status: "completed".into(),
            conclusion: Some("action_required".into()),
        })
        .collect();
    view.candidates = (0..MAX_CANDIDATES)
        .map(|n| CandidateView {
            candidate_id: u64::MAX - n as u64,
            pull_request: worst_reference(u64::MAX),
            state: CandidateState::Presented,
            source_run_id: run(),
            source_call_id: quotes(MAX_NAME_BYTES),
        })
        .collect();
    view
}

#[test]
fn the_largest_valid_thread_reply_fits_the_default_frame() {
    let view = worst_view();
    view.validate().unwrap();
    encode_frame(&view, DEFAULT_FRAME_BYTES).expect("fits the default frame");
}

#[test]
fn a_reply_with_too_many_links_a_stray_focus_or_a_long_title_is_refused() {
    let base = sample_thread_view();
    base.validate().unwrap();

    let mut many = base.clone();
    let first = many.links[0].clone();
    many.links = (0..=MAX_LINKS as u64)
        .map(|n| {
            let mut link = first.clone();
            link.link.link_revision = Revision(100 + n);
            link
        })
        .collect();
    many.focus = None;
    assert!(matches!(
        many.validate(),
        Err(ValidationError::TooMany { field: "links", .. })
    ));

    let mut stray = base.clone();
    stray.focus.as_mut().unwrap().link_revision = Revision(999);
    assert!(matches!(
        stray.validate(),
        Err(ValidationError::Inconsistent { field: "focus", .. })
    ));

    let mut twice = base.clone();
    twice.links[1].link.link_revision = twice.links[0].link.link_revision;
    assert!(matches!(
        twice.validate(),
        Err(ValidationError::Inconsistent { field: "links", .. })
    ));

    let mut long = base.clone();
    long.links[1].title = Some("t".repeat(MAX_SUMMARY_TITLE_BYTES + 1));
    assert!(matches!(
        long.validate(),
        Err(ValidationError::TooLong {
            field: "summary_title",
            ..
        })
    ));
    long.links[1].title = Some("t".repeat(MAX_SUMMARY_TITLE_BYTES));
    long.validate().unwrap();
}
