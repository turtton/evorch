//! The wire contract of a thread with several linked pull requests (protocol v35).

mod common;

#[allow(unused_imports)]
use common::*;

use common::areas::pull_requests::thread_view as sample_thread_view;
use serde_json::json;
use workbench_protocol::framing::encode_frame;
use workbench_protocol::ids::RunId;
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
                origin: LinkOrigin::Automatic,
                linked_at: UnixMillis(u64::MAX),
                source: Some(LinkSource {
                    run_id: RunId::new("r".repeat(MAX_LINK_SOURCE_BYTES)).unwrap(),
                    call_id: "c".repeat(MAX_LINK_SOURCE_BYTES),
                }),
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
    snapshot.diff_totals = Some(DiffTotalsView::Counts {
        changed_files: u32::MAX,
        additions: u32::MAX,
        deletions: u32::MAX,
    });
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

// Given: an automatic link that names its call, and links that name one wrongly
// When: the reply is validated and sent
// Then: the source is kept on the wire for an automatic link, and an id that is too long, empty or
//       holds a character that needs escaping, or a source on a link that is not automatic, is refused
#[test]
fn only_an_automatic_link_names_its_call_and_in_a_plain_alphabet() {
    let mut view = sample_thread_view();
    let mut link = view.links[0].link.clone();
    link.origin = LinkOrigin::Automatic;
    link.source = Some(LinkSource {
        run_id: RunId::new("run-1.a:b_c").unwrap(),
        call_id: "call_0-1".into(),
    });
    view.links[0].link = link.clone();
    view.validate().unwrap();
    let json = serde_json::to_value(&view.links[0].link).unwrap();
    assert_eq!(json["origin"], "automatic");
    assert_eq!(json["source"]["call_id"], "call_0-1");
    let back: LinkView = serde_json::from_value(json).unwrap();
    assert_eq!(back, link);

    for call_id in ["", "a\"b", "a b", &"c".repeat(MAX_LINK_SOURCE_BYTES + 1)] {
        let mut bad = view.clone();
        bad.links[0].link.source.as_mut().unwrap().call_id = call_id.into();
        assert!(
            matches!(
                bad.validate(),
                Err(ValidationError::InvalidChars {
                    field: "source_call_id"
                })
            ),
            "{call_id:?}"
        );
    }
    let mut long_run = view.clone();
    long_run.links[0].link.source.as_mut().unwrap().run_id =
        RunId::new("r".repeat(MAX_LINK_SOURCE_BYTES + 1)).unwrap();
    assert!(long_run.validate().is_err());
    let mut quoted_run = view.clone();
    quoted_run.links[0].link.source.as_mut().unwrap().run_id = RunId::new("run\"1").unwrap();
    assert!(quoted_run.validate().is_err());

    let mut explicit = view.clone();
    explicit.links[0].link.origin = LinkOrigin::Explicit;
    assert!(matches!(
        explicit.validate(),
        Err(ValidationError::Inconsistent {
            field: "source",
            ..
        })
    ));
}

#[test]
fn diff_totals_round_trip_and_refuse_unknown_fields_in_either_state() {
    let sample = sample_thread_view().focus.unwrap().snapshot.unwrap();
    let base = serde_json::to_value(&sample).unwrap();
    let with = |totals: serde_json::Value| {
        let mut wire = base.clone();
        wire["diff_totals"] = totals;
        serde_json::from_value::<SnapshotView>(wire)
    };
    let counts = json!({"state": "counts", "changed_files": 12, "additions": 340, "deletions": 56});
    for totals in [counts.clone(), json!({"state": "unreadable"})] {
        let parsed = with(totals.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&parsed).unwrap()["diff_totals"],
            totals
        );
    }

    let mut absent = base.clone();
    absent.as_object_mut().unwrap().remove("diff_totals");
    let parsed: SnapshotView = serde_json::from_value(absent.clone()).unwrap();
    assert_eq!(parsed.diff_totals, None);
    assert_eq!(serde_json::to_value(&parsed).unwrap(), absent);

    let mut extra = counts;
    extra["files"] = json!(["a.rs"]);
    for refused in [
        json!({"state": "unreadable", "additions": 123}),
        extra,
        json!({"state": "unknown"}),
    ] {
        assert!(with(refused.clone()).is_err(), "{refused}");
    }
}
