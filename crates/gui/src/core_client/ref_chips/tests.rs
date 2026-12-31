//! What the chips say and which icon each takes, for the references a real core resolved
//! (`h1_refs.json`: the `artifact_refs` of a lane's report as `GetLane` returned them).

use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::namespaces::{artifacts::ArtifactRef, pull_requests::DiffTotalsView};

use super::*;

const PICTURE_ELSEWHERE: &str = "Picture shown in its own conversation";

fn replies() -> Vec<ReportRefView> {
    serde_json::from_str(include_str!("h1_refs.json")).unwrap()
}

/// The reference the core resolved `refs[at]` to.
fn resolved(refs: &[ReportRefView], at: usize) -> ArtifactRef {
    let Some(RefResolution::Artifact { metadata }) = &refs[at].resolution else {
        panic!("an artifact was expected at {at}");
    };
    metadata.reference.clone()
}

/// The chips of `refs` drawn alone; the state is what the last frame asked for.
fn chips(
    refs: Vec<ReportRefView>,
    unreadable: u32,
    selected: Option<(ProjectId, ThreadId)>,
) -> Harness<'static, Vec<CardCandidate>> {
    let cache = Cache::default();
    let mut harness = Harness::builder()
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .with_size(vec2(640.0, 900.0))
        .build_ui_state(
            move |ui, asked: &mut Vec<CardCandidate>| {
                asked.clear();
                let selected = selected.as_ref().map(|(project, thread)| (project, thread));
                report_refs(ui, &cache, &refs, unreadable, selected, None, asked);
            },
            Vec::new(),
        );
    harness.run_steps(2);
    harness
}

fn count(harness: &Harness<'_, Vec<CardCandidate>>, label: &str) -> usize {
    harness.query_all_by_label(label).count()
}

// Given: the eight references of a report, from a conversation that is not the lane's
// When: they are drawn
// Then: each reads as what it resolved to, with the icon of its media type, and only the image
//       asks for a picture
#[test]
fn each_resolved_reference_reads_as_what_it_is() {
    let refs = replies();
    let image = resolved(&refs, 0);
    let harness = chips(refs, 0, None);
    assert_eq!(count(&harness, "Artifact unavailable (not found)"), 2);
    assert_eq!(count(&harness, "Pull request unavailable (unlinked)"), 1);
    assert_eq!(
        count(
            &harness,
            &icons::with_icon(icons::GIT_PULL_REQUEST, "owner/repo#7 · Add refs")
        ),
        1
    );
    assert_eq!(
        count(
            &harness,
            "Open · Review: Approved · CI passing · feature → main"
        ),
        1
    );
    assert_eq!(count(&harness, "docs/out.txt"), 1);
    assert_eq!(count(&harness, "https://example.invalid/page"), 1);
    assert_eq!(count(&harness, icons::IMAGE), 1);
    assert_eq!(count(&harness, icons::FILE_HTML), 1);
    assert_eq!(count(&harness, PICTURE_ELSEWHERE), 1);
    assert_eq!(count(&harness, "Open shot.png"), 0);
    assert_eq!(count(&harness, "Open page.html"), 0);
    assert_eq!(harness.state(), &[CardCandidate::Image(image)]);
}

// Given: the same references in the lane's own conversation
// When: they are drawn
// Then: the image and the page have Open and each asks for its own kind of picture
#[test]
fn the_selected_conversations_artifacts_have_open_and_a_page_picture() {
    let refs = replies();
    let (image, page) = (resolved(&refs, 0), resolved(&refs, 1));
    let selected = Some((image.project.clone(), image.thread.clone()));
    let harness = chips(refs, 0, selected);
    assert_eq!(count(&harness, "Open shot.png"), 1);
    assert_eq!(count(&harness, "Open page.html"), 1);
    assert_eq!(count(&harness, PICTURE_ELSEWHERE), 0);
    assert_eq!(
        harness.state(),
        &[CardCandidate::Image(image), CardCandidate::Page(page)]
    );
}

// Given: a reference the core could not resolve, for each reason, and stored ones it left out
// When: they are drawn
// Then: the reason is said in words, nothing is asked for, and the number left out is said
#[test]
fn every_reason_and_the_unreadable_count_are_said() {
    for (reason, words) in [
        (RefUnavailableReason::NotFound, "not found"),
        (RefUnavailableReason::Unlinked, "unlinked"),
        (RefUnavailableReason::Denied, "denied"),
        (RefUnavailableReason::Unverified, "unverified"),
        (RefUnavailableReason::Unreadable, "unreadable"),
    ] {
        let mut lost = replies().swap_remove(0);
        lost.resolution = Some(RefResolution::Unavailable { reason });
        let harness = chips(vec![lost], 2, None);
        assert_eq!(
            count(&harness, &format!("Artifact unavailable ({words})")),
            1
        );
        assert_eq!(count(&harness, "2 reference(s) unreadable"), 1);
        assert!(harness.state().is_empty());
    }
    assert_eq!(media_icon("text/plain"), icons::FILE_TEXT);
}

// Given: a resolved pull request card with totals, with totals that cannot be read and with none,
//        and an unavailable pull request and a text reference
// When: they are drawn
// Then: the totals or that they cannot be read are said beside the card's facts, and nothing
//       stands for totals that were never stored
#[test]
fn a_pull_request_chip_says_its_diff_totals_only_when_they_are_stored() {
    const UNREADABLE: &str = "Diff totals could not be read";
    let counts = |changed_files, additions, deletions| DiffTotalsView::Counts {
        changed_files,
        additions,
        deletions,
    };
    let chip = |totals| {
        let mut item = replies().swap_remove(4);
        let Some(RefResolution::PullRequest { card }) = &mut item.resolution else {
            panic!("a pull request was expected");
        };
        card.diff_totals = totals;
        item
    };
    let title = icons::with_icon(icons::GIT_PULL_REQUEST, "owner/repo#7 · Add refs");
    for (totals, said) in [
        (Some(counts(12, 340, 56)), Some("12 files +340 \u{2212}56")),
        (Some(counts(1, 1, 0)), Some("1 file +1 \u{2212}0")),
        (Some(DiffTotalsView::Unreadable {}), Some(UNREADABLE)),
        (None, None),
    ] {
        let harness = chips(vec![chip(totals)], 0, None);
        assert_eq!(count(&harness, &title), 1, "{totals:?}");
        if let Some(said) = said {
            assert_eq!(count(&harness, said), 1, "{totals:?}");
        }
        let lines = harness.query_all_by_label_contains(" file").count()
            + harness.query_all_by_label(UNREADABLE).count();
        assert_eq!(lines, usize::from(said.is_some()), "{totals:?}");
    }

    let unavailable = replies().swap_remove(5);
    let mut text = replies().swap_remove(6);
    text.claim = LaneReportRefView::Text {
        text: "see the pull request".into(),
    };
    let harness = chips(vec![unavailable, text], 0, None);
    assert_eq!(count(&harness, "Pull request unavailable (unlinked)"), 1);
    assert_eq!(count(&harness, "see the pull request"), 1);
    assert_eq!(harness.query_all_by_label_contains(" file").count(), 0);
    assert_eq!(count(&harness, UNREADABLE), 0);
}
