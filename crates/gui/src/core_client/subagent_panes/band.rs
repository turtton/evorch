//! The band of finished subagents: one row under the list, where a run that ended is
//! picked to read its text. Narrow, the runs are one dropdown; wide, they are a row to
//! scroll sideways. Either way they are the same candidates, each with how it ended and
//! whether that was read.
use egui::{ComboBox, RichText, ScrollArea, Ui, WidgetInfo, WidgetType};
use workbench_protocol::ids::RunId;

use super::layout;
use crate::panes::phase_glyph::phase_glyph;
use crate::panes::tab_attention::{PaneAttention, tab_title, thread_phase_attention};
use crate::theme::text::section;
use crate::theme::tokens::{ThreadRunPhase, phase_hint};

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

/// What the band is drawn from.
pub struct Band<'a> {
    pub candidates: &'a [Candidate],
    pub open: Option<&'a RunId>,
    /// The strongest of what is unread among all the candidates, which the closed dropdown
    /// shows whichever one is selected.
    pub unread: PaneAttention,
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

/// The band's row; returns the run the person picked, to open or to close.
pub fn row(ui: &mut Ui, band: &Band<'_>) -> Option<RunId> {
    let mut picked = None;
    if layout::dropdown(ui.available_width()) {
        let count = band.candidates.len();
        let title = band.selected().map_or_else(
            || format!("Finished subagents ({count})"),
            |selected| selected.name.clone(),
        );
        let unread = band.unread_count();
        let name = format!(
            "Finished subagents: {count}{}",
            if unread == 0 {
                String::new()
            } else {
                format!(", {unread} unread")
            }
        );
        let response = ComboBox::from_id_salt("subagent-finished-band")
            .width(ui.available_width())
            .selected_text(tab_title(title, band.unread))
            .show_ui(ui, |ui| {
                ui.label(section("Finished subagents"));
                for item in band.candidates {
                    if candidate(ui, item, Some(&item.run) == band.open, false) {
                        picked = Some(item.run.clone());
                        ui.close();
                    }
                }
            });
        accessible_combo(&response.response, &name);
    } else {
        ScrollArea::horizontal()
            .id_salt("subagent-finished-strip")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(section("Finished"));
                    for item in band.candidates {
                        if candidate(ui, item, Some(&item.run) == band.open, true) {
                            picked = Some(item.run.clone());
                        }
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
        let candidates = candidates();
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
                        },
                    );
                });
                inner.set(response.response.rect);
            });
        harness.run();
        (harness, took.get())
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
