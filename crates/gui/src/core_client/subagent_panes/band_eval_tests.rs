//! The band's evaluation section drawn on its own: how it joins the finished runs in the
//! dropdown and in the row, and that it stays when there is no run and no evaluation at all.
use std::cell::Cell;
use std::rc::Rc;

use egui::{Rect, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use workbench_protocol::ids::{EvaluationGroupId, EvaluationMemberId, RunId};
use workbench_protocol::namespaces::evaluation::EvaluationMemberPhase;

use super::band::{Band, Candidate, EvalCandidate, EvalSection, row};
use crate::core_client::features::evaluation::related::EvalKey;
use crate::panes::tab_attention::PaneAttention;
use crate::theme::tokens::ThreadRunPhase;

fn runs() -> Vec<Candidate> {
    [
        ("run-1c", ThreadRunPhase::Error, true),
        ("run-1b", ThreadRunPhase::Stopped, false),
        ("run-1a", ThreadRunPhase::Done, true),
    ]
    .into_iter()
    .map(|(run, phase, unread)| Candidate {
        run: RunId::new(run).unwrap(),
        name: format!("{run}-with-a-rather-long-name-to-fill-the-strip"),
        phase,
        unread,
    })
    .collect()
}

fn evals() -> Vec<EvalCandidate> {
    [("g-1", "m-1"), ("g-2", "m-1")]
        .into_iter()
        .map(|(group, member)| {
            EvalCandidate::new(
                EvalKey {
                    group: EvaluationGroupId::new(group).unwrap(),
                    member: EvaluationMemberId::new(member).unwrap(),
                },
                EvaluationMemberPhase::Finished,
            )
        })
        .collect()
}

/// The band drawn in a ui exactly `width` wide, in a window a little wider: with the three
/// runs or none, and with the evaluation section or not. Returns the harness and the room the
/// band took.
fn drawn(
    width: f32,
    with_runs: bool,
    section: Option<&[EvalCandidate]>,
) -> (Harness<'static>, Rect) {
    let runs = if with_runs { runs() } else { Vec::new() };
    let section: Option<Vec<EvalCandidate>> = section.map(<[EvalCandidate]>::to_vec);
    let took = Rc::new(Cell::new(Rect::NOTHING));
    let inner = Rc::clone(&took);
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(vec2(width + 60.0, 160.0))
        .build_ui(move |ui| {
            let response = ui.allocate_ui(vec2(width, 120.0), |ui| {
                row(
                    ui,
                    &Band {
                        candidates: &runs,
                        open: None,
                        unread: PaneAttention::Error,
                        evals: section.as_deref().map(|candidates| EvalSection {
                            candidates,
                            open: None,
                            summary: if candidates.is_empty() {
                                "partial: 1 group(s) checked"
                            } else {
                                "checked 2 groups"
                            },
                            note: "Checked 2 groups.",
                            failed: candidates.is_empty(),
                        }),
                    },
                );
            });
            inner.set(response.response.rect);
        });
    harness.run();
    (harness, took.get())
}

// Given: a band of finished runs and two evaluation members of the thread
// When: it is drawn 300, 760 and 800 points wide
// Then: up to 760, inclusive, one dropdown names both counts; at 800 a row of chips offers
//       the same two evaluations under their accessible names, with how far the reading
//       came and no button to read again; neither takes more width than it has
#[test]
fn the_evaluations_join_the_runs_in_the_dropdown_and_in_the_row() {
    let evals = evals();
    for (width, dropdown) in [(300.0, true), (760.0, true), (800.0, false)] {
        let (harness, took) = drawn(width, true, Some(&evals));
        assert!(
            took.width() <= width + 0.5,
            "{width}: the band took {took:?}"
        );
        let combo = harness
            .query_all_by_label("Finished: 3, 2 unread; Evaluations: 2")
            .count();
        assert_eq!(combo == 1, dropdown, "{width}");
        let chips = evals
            .iter()
            .filter(|item| harness.query_by_label(&item.accessible_name()).is_some())
            .count();
        assert_eq!(chips == 2, !dropdown, "{width}: {chips} chips");
        assert_eq!(
            harness.query_by_label("checked 2 groups").is_some(),
            !dropdown,
            "{width}"
        );
        assert!(harness.query_by_label("Retry").is_none(), "nothing failed");
    }
}

// Given: the band with no evaluation section (the evaluation feature is not there)
// When: it is drawn narrow and wide
// Then: nothing of evaluations shows and the dropdown's name is the runs' alone
#[test]
fn without_the_evaluation_feature_the_band_is_the_runs_alone() {
    let (narrow, _) = drawn(300.0, true, None);
    assert!(narrow.query_by_label_contains("Evaluations").is_none());
    let (wide, _) = drawn(800.0, true, None);
    assert!(wide.query_by_label_contains("Evaluations").is_none());
}

// Given: a band with no finished run and no evaluation found, a read of which failed
// When: it is drawn 300, 760 and 800 points wide
// Then: it still offers how far the reading came and the way to read again: the dropdown is
//       named with a count of none and says the reading's extent; the row has the extent and
//       the button; neither takes more width than it has
#[test]
fn with_no_candidate_the_band_still_says_what_was_checked_and_asks_again() {
    for (width, dropdown) in [(300.0, true), (760.0, true), (800.0, false)] {
        let (harness, took) = drawn(width, false, Some(&[]));
        assert!(
            took.width() <= width + 0.5,
            "{width}: the band took {took:?}"
        );
        assert_eq!(
            harness.query_all_by_label("Evaluations: 0").count() == 1,
            dropdown,
            "{width}"
        );
        assert_eq!(
            harness
                .query_by_label_contains("partial: 1 group(s) checked")
                .is_some(),
            !dropdown,
            "{width}: the row says it; the dropdown has it in its title"
        );
        assert_eq!(
            harness.query_by_label("Retry").is_some(),
            !dropdown,
            "{width}"
        );
        assert!(harness.query_by_label_contains("Finished").is_none());
    }
}
