//! The band under the list of the Subagents tab: one row where a finished subagent, or an
//! evaluation of the thread, is picked to be read. Narrow, they are one dropdown; wide, they
//! are a row to scroll sideways. Either way they are the same candidates: each run with how
//! it ended and whether that was read, each evaluation with how far it came.
use egui::{ComboBox, Label, RichText, ScrollArea, Ui, WidgetInfo, WidgetType};
use workbench_protocol::ids::RunId;

use super::layout;
use crate::core_client::features::evaluation::related::EvalKey;
use crate::panes::evaluation_widgets::member_phase_label;
use crate::panes::phase_glyph::phase_glyph;
use crate::panes::tab_attention::{PaneAttention, tab_title, thread_phase_attention};
use crate::theme::text::{muted, section};
use crate::theme::tokens::{ThreadRunPhase, phase_hint};
use crate::theme::widgets::ghost;

/// How many characters of a name a chip of the wide row shows; the whole name is its hover
/// text and its accessible name.
const CHIP_CHARS: usize = 28;

/// A finished subagent the band offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub run: RunId,
    /// The run's name when it is known, else its id.
    pub name: String,
    /// How it ended, as the run's phase shows it.
    pub phase: ThreadRunPhase,
    /// How it ended was not read yet.
    pub unread: bool,
}

impl Candidate {
    fn attention(&self) -> PaneAttention {
        if self.unread {
            thread_phase_attention(self.phase)
        } else {
            PaneAttention::None
        }
    }

    /// What names the candidate to a screen reader: the run, how it ended and the state.
    pub fn accessible_name(&self) -> String {
        let unread = if self.unread { ", unread" } else { "" };
        format!("{}, {}{unread}", self.name, phase_hint(self.phase))
    }
}

/// An evaluation member of the thread the band offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalCandidate {
    pub key: EvalKey,
    /// The group and the member, as the chip says them.
    pub label: String,
    /// How far the member came, in the words of the Evaluations tab.
    pub phase: &'static str,
}

impl EvalCandidate {
    pub fn new(
        key: EvalKey,
        phase: workbench_protocol::namespaces::evaluation::EvaluationMemberPhase,
    ) -> Self {
        Self {
            label: format!("{} · {}", key.group.as_str(), key.member.as_str()),
            phase: member_phase_label(phase),
            key,
        }
    }

    /// What names the candidate to a screen reader: the evaluation and how far it came.
    pub fn accessible_name(&self) -> String {
        format!("Evaluation {}, {}", self.label, self.phase)
    }
}

/// What the band says of the evaluations: what was confirmed, and what was not looked at.
pub struct EvalSection<'a> {
    pub candidates: &'a [EvalCandidate],
    pub open: Option<&'a EvalKey>,
    /// The few words that tell how far the reading came, beside the candidates.
    pub summary: &'a str,
    /// The whole account of what was and was not looked at.
    pub note: &'a str,
}

/// What the band is drawn from.
pub struct Band<'a> {
    pub candidates: &'a [Candidate],
    pub open: Option<&'a RunId>,
    /// The strongest of what is unread among all the candidates, which the closed dropdown
    /// shows whichever one is selected.
    pub unread: PaneAttention,
    /// The evaluations of the thread, while they can be read at all.
    pub evals: Option<EvalSection<'a>>,
}

/// What the person picked in the band.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    /// A finished run, to open or to close.
    Run(RunId),
    /// An evaluation member, to open or to close.
    Eval(EvalKey),
    /// Read the evaluations of the thread again.
    Refresh,
}

impl Band<'_> {
    fn unread_count(&self) -> usize {
        self.candidates.iter().filter(|c| c.unread).count()
    }

    fn selected(&self) -> Option<&Candidate> {
        self.candidates
            .iter()
            .find(|candidate| Some(&candidate.run) == self.open)
    }

    fn selected_eval(&self) -> Option<&EvalCandidate> {
        let section = self.evals.as_ref()?;
        section
            .candidates
            .iter()
            .find(|candidate| Some(&candidate.key) == section.open)
    }

    fn eval_count(&self) -> usize {
        self.evals
            .as_ref()
            .map_or(0, |evals| evals.candidates.len())
    }

    /// What the closed dropdown says when nothing is selected.
    fn title(&self) -> String {
        let runs = self.candidates.len();
        let evals = self.eval_count();
        match (runs, evals) {
            (0, evals) => format!("Evaluations ({evals})"),
            (runs, 0) => format!("Finished subagents ({runs})"),
            (runs, evals) => format!("Finished subagents ({runs}) · Evaluations ({evals})"),
        }
    }

    /// The dropdown's accessible name: how many of each, and how many runs are unread.
    fn name(&self) -> String {
        let mut parts = Vec::new();
        if !self.candidates.is_empty() {
            let unread = self.unread_count();
            parts.push(format!(
                "Finished subagents: {}{}",
                self.candidates.len(),
                if unread == 0 {
                    String::new()
                } else {
                    format!(", {unread} unread")
                }
            ));
        }
        if self.eval_count() > 0 {
            parts.push(format!("Evaluations: {}", self.eval_count()));
        }
        parts.join("; ")
    }
}

fn shorten(name: &str) -> String {
    if name.chars().count() <= CHIP_CHARS {
        return name.to_owned();
    }
    let kept: String = name.chars().take(CHIP_CHARS - 1).collect();
    format!("{kept}…")
}

/// One candidate: how it ended, then its name marked when unread. The glyph is the one the
/// run cards use, and stays when the run is read.
fn candidate(ui: &mut Ui, candidate: &Candidate, selected: bool, shorten_name: bool) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        phase_glyph(ui, candidate.phase);
        let name = if shorten_name {
            shorten(&candidate.name)
        } else {
            candidate.name.clone()
        };
        let text = match candidate.attention().color() {
            Some(color) => RichText::new(format!("• {name}")).color(color),
            None => RichText::new(name),
        };
        let response = ui.selectable_label(selected, text);
        let label = candidate.accessible_name();
        response.widget_info(|| {
            WidgetInfo::selected(WidgetType::SelectableLabel, true, selected, label.clone())
        });
        clicked = response.on_hover_text(label).clicked();
    });
    clicked
}

/// One evaluation member.
fn eval_candidate(ui: &mut Ui, item: &EvalCandidate, selected: bool, shorten_name: bool) -> bool {
    let text = if shorten_name {
        shorten(&item.label)
    } else {
        item.label.clone()
    };
    let response = ui.selectable_label(selected, text);
    let label = item.accessible_name();
    response.widget_info(|| {
        WidgetInfo::selected(WidgetType::SelectableLabel, true, selected, label.clone())
    });
    response.on_hover_text(label).clicked()
}

/// The band's row; returns what the person picked.
pub fn row(ui: &mut Ui, band: &Band<'_>) -> Option<Pick> {
    let mut picked = None;
    if layout::dropdown(ui.available_width()) {
        let title = band
            .selected()
            .map(|selected| selected.name.clone())
            .or_else(|| band.selected_eval().map(|selected| selected.label.clone()))
            .unwrap_or_else(|| band.title());
        let name = band.name();
        let response = ComboBox::from_id_salt("subagent-finished-band")
            .width(ui.available_width())
            .selected_text(tab_title(title, band.unread))
            .show_ui(ui, |ui| {
                if !band.candidates.is_empty() {
                    ui.label(section("Finished subagents"));
                }
                for item in band.candidates {
                    if candidate(ui, item, Some(&item.run) == band.open, false) {
                        picked = Some(Pick::Run(item.run.clone()));
                        ui.close();
                    }
                }
                let Some(evals) = &band.evals else {
                    return;
                };
                ui.label(section("Evaluations of this thread"));
                for item in evals.candidates {
                    if eval_candidate(ui, item, Some(&item.key) == evals.open, false) {
                        picked = Some(Pick::Eval(item.key.clone()));
                        ui.close();
                    }
                }
                ui.add(Label::new(muted(evals.note)).wrap());
                if ui.add(ghost("Check evaluations again")).clicked() {
                    picked = Some(Pick::Refresh);
                    ui.close();
                }
            });
        accessible_combo(&response.response, &name);
    } else {
        ScrollArea::horizontal()
            .id_salt("subagent-finished-strip")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if !band.candidates.is_empty() {
                        ui.label(section("Finished"));
                    }
                    for item in band.candidates {
                        if candidate(ui, item, Some(&item.run) == band.open, true) {
                            picked = Some(Pick::Run(item.run.clone()));
                        }
                    }
                    let Some(evals) = &band.evals else {
                        return;
                    };
                    if !band.candidates.is_empty() {
                        ui.separator();
                    }
                    ui.label(section("Evaluations"));
                    for item in evals.candidates {
                        if eval_candidate(ui, item, Some(&item.key) == evals.open, true) {
                            picked = Some(Pick::Eval(item.key.clone()));
                        }
                    }
                    ui.label(muted(evals.summary)).on_hover_text(evals.note);
                    if ui
                        .add(ghost("Check again"))
                        .on_hover_text("Read the evaluations of this thread again")
                        .clicked()
                    {
                        picked = Some(Pick::Refresh);
                    }
                });
            });
    }
    picked
}

fn accessible_combo(response: &egui::Response, name: &str) {
    let enabled = response.enabled();
    response.widget_info(|| WidgetInfo::labeled(WidgetType::ComboBox, enabled, name));
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use egui::{Rect, vec2};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;

    fn candidates() -> Vec<Candidate> {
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

    /// The band drawn in a ui exactly `width` wide, in a window a little wider. Returns the
    /// harness and the room the band took.
    fn drawn(width: f32) -> (Harness<'static>, Rect) {
        drawn_with(width, false)
    }

    fn evals() -> Vec<EvalCandidate> {
        [("g-1", "m-1"), ("g-2", "m-1")]
            .into_iter()
            .map(|(group, member)| {
                EvalCandidate::new(
                    EvalKey {
                        group: workbench_protocol::ids::EvaluationGroupId::new(group).unwrap(),
                        member: workbench_protocol::ids::EvaluationMemberId::new(member).unwrap(),
                    },
                    workbench_protocol::namespaces::evaluation::EvaluationMemberPhase::Finished,
                )
            })
            .collect()
    }

    fn drawn_with(width: f32, with_evals: bool) -> (Harness<'static>, Rect) {
        let candidates = candidates();
        let evals = evals();
        let took = Rc::new(Cell::new(Rect::NOTHING));
        let inner = Rc::clone(&took);
        let mut harness = Harness::builder()
            .with_size(vec2(width + 60.0, 160.0))
            .build_ui(move |ui| {
                let response = ui.allocate_ui(vec2(width, 120.0), |ui| {
                    row(
                        ui,
                        &Band {
                            candidates: &candidates,
                            open: None,
                            unread: PaneAttention::Error,
                            evals: with_evals.then_some(EvalSection {
                                candidates: &evals,
                                open: None,
                                summary: "checked 2 groups",
                                note: "Checked 2 groups.",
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
    //       came and a button to read again; neither takes more width than it has
    #[test]
    fn the_evaluations_join_the_runs_in_the_dropdown_and_in_the_row() {
        for (width, dropdown) in [(300.0, true), (760.0, true), (800.0, false)] {
            let (harness, took) = drawn_with(width, true);
            assert!(
                took.width() <= width + 0.5,
                "{width}: the band took {took:?}"
            );
            let combo = harness
                .query_all_by_label("Finished subagents: 3, 2 unread; Evaluations: 2")
                .count();
            assert_eq!(combo == 1, dropdown, "{width}");
            let chips = evals()
                .iter()
                .filter(|item| harness.query_by_label(&item.accessible_name()).is_some())
                .count();
            assert_eq!(chips == 2, !dropdown, "{width}: {chips} chips");
            assert_eq!(
                harness.query_by_label("checked 2 groups").is_some(),
                !dropdown,
                "{width}"
            );
        }
    }

    // Given: the band with no evaluation section (the evaluation feature is not there)
    // When: it is drawn narrow and wide
    // Then: nothing of evaluations shows and the dropdown's name is the runs' alone
    #[test]
    fn without_the_evaluation_feature_the_band_is_the_runs_alone() {
        let (narrow, _) = drawn(300.0);
        assert!(narrow.query_by_label_contains("Evaluations").is_none());
        let (wide, _) = drawn(800.0);
        assert!(wide.query_by_label_contains("Evaluations").is_none());
        assert!(wide.query_by_label("Check again").is_none());
    }

    // Given: a band whose candidates ended three ways, two of them unread
    // When: it is drawn 300, 760 and 800 points wide
    // Then: up to 760, inclusive, the candidates are one dropdown named with their number
    //       and unread count; at 800 they are a row of chips with the same names; neither
    //       takes more width than it has
    #[test]
    fn the_band_is_one_dropdown_up_to_760_points_and_a_row_beyond() {
        for (width, dropdown) in [(300.0, true), (760.0, true), (800.0, false)] {
            let (harness, took) = drawn(width);
            assert!(
                took.width() <= width + 0.5,
                "{width}: the band took {took:?}"
            );
            let combo = harness
                .query_all_by_label("Finished subagents: 3, 2 unread")
                .count();
            assert_eq!(combo == 1, dropdown, "{width}");
            let chips = candidates()
                .iter()
                .filter(|candidate| {
                    harness
                        .query_by_label(&candidate.accessible_name())
                        .is_some()
                })
                .count();
            assert_eq!(chips == 3, !dropdown, "{width}: {chips} chips");
        }
    }

    // Given: the same candidates offered as a row and as a dropdown's list
    // When: either is drawn
    // Then: every one has the glyph of how it ended and its unread state in its name; one
    //       read still names how it ended
    #[test]
    fn a_candidate_names_how_it_ended_and_whether_it_is_unread() {
        let names: Vec<_> = candidates()
            .iter()
            .map(Candidate::accessible_name)
            .collect();
        assert!(
            names[0].ends_with(", unread") && names[0].contains(phase_hint(ThreadRunPhase::Error))
        );
        assert!(
            !names[1].contains("unread") && names[1].contains(phase_hint(ThreadRunPhase::Stopped))
        );
        assert!(
            names[2].ends_with(", unread") && names[2].contains(phase_hint(ThreadRunPhase::Done))
        );
        let (harness, _) = drawn(800.0);
        for name in &names {
            harness.get_by_label(name);
        }
    }
}
