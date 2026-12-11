//! Evaluation words and badges shared by the embedded workbench's Evaluations panel and the
//! core client's evaluation feature (ADR 0045).
//!
//! Pure over egui, the theme and protocol types: nothing here reads the evaluation files.
//! The embedded panel maps its own phases to the protocol's before it draws them.

use egui::{
    Align, Color32, CornerRadius, Label, Layout, Rect, Response, RichText, Role, Sense, Stroke, Ui,
    WidgetInfo,
};
use workbench_protocol::namespaces::evaluation::{
    EvaluationGroupPhase, EvaluationMemberPhase, EvaluationProblemKind, EvaluationTrialCounts,
};

use super::phase_glyph::{self, Glyph};
use crate::theme::text::muted;
use crate::theme::tokens::{R_MD, SP_3, palette};
use crate::theme::widgets::{badge, spinner_with, status_dot, surface_frame};

/// What "unverified" means, wherever it is shown.
pub const UNVERIFIED_HINT: &str = "Nothing shows that the evaluation process still runs or how it ended: it was started by another session. Its files are shown as they are.";

#[must_use]
pub fn phase_color(running: bool, bad: bool, unverified: bool) -> Color32 {
    if running {
        palette().RUNNING
    } else if bad {
        palette().ERROR_FG
    } else if unverified {
        palette().WARNING_FG
    } else {
        palette().SUCCESS
    }
}

#[must_use]
pub const fn group_phase_label(phase: EvaluationGroupPhase) -> &'static str {
    match phase {
        EvaluationGroupPhase::Running => "Running",
        EvaluationGroupPhase::Finished => "Finished",
        EvaluationGroupPhase::Incomplete => "Incomplete",
        EvaluationGroupPhase::Unverified => "Unverified",
        EvaluationGroupPhase::Partial => "Partial",
    }
}

#[must_use]
pub const fn member_phase_label(phase: EvaluationMemberPhase) -> &'static str {
    match phase {
        EvaluationMemberPhase::Starting => "Starting",
        EvaluationMemberPhase::RunningTrials => "Running trials",
        EvaluationMemberPhase::Reporting => "Reporting",
        EvaluationMemberPhase::Finished => "Finished",
        EvaluationMemberPhase::FinishedWithoutReport => "Finished without a report",
        EvaluationMemberPhase::Failed => "Failed",
        EvaluationMemberPhase::Unverified => "Unverified",
    }
}

#[must_use]
pub const fn member_is_active(phase: EvaluationMemberPhase) -> bool {
    matches!(
        phase,
        EvaluationMemberPhase::Starting
            | EvaluationMemberPhase::RunningTrials
            | EvaluationMemberPhase::Reporting
    )
}

pub fn group_badge(ui: &mut Ui, phase: EvaluationGroupPhase) -> Response {
    let color = phase_color(
        phase == EvaluationGroupPhase::Running,
        phase == EvaluationGroupPhase::Incomplete,
        matches!(
            phase,
            EvaluationGroupPhase::Unverified | EvaluationGroupPhase::Partial
        ),
    );
    badge(ui, group_phase_label(phase), palette().CANVAS, color)
}

pub fn member_badge(ui: &mut Ui, phase: EvaluationMemberPhase) -> Response {
    let response = member_badge_plain(ui, phase);
    if phase == EvaluationMemberPhase::Unverified {
        response.on_hover_text(UNVERIFIED_HINT)
    } else {
        response
    }
}

/// The badge without its hover, for a surface that says the same in a tooltip of its own.
fn member_badge_plain(ui: &mut Ui, phase: EvaluationMemberPhase) -> Response {
    badge(
        ui,
        member_phase_label(phase),
        palette().CANVAS,
        member_tone(phase),
    )
}

#[must_use]
pub const fn problem_word(kind: EvaluationProblemKind) -> &'static str {
    match kind {
        EvaluationProblemKind::Malformed => "malformed",
        EvaluationProblemKind::UnsupportedSchema => "unsupported_schema",
        EvaluationProblemKind::TooLarge => "too_large",
        EvaluationProblemKind::PermissionDenied => "permission_denied",
        EvaluationProblemKind::UnsafePath => "unsafe_path",
        EvaluationProblemKind::Io => "io",
    }
}

pub fn problem_line(ui: &mut Ui, problem: &str) -> Response {
    ui.colored_label(palette().WARNING_FG, format!("Artifact problem: {problem}"))
}

pub fn crumb(ui: &mut Ui) -> Response {
    ui.label(muted("›"))
}

/// The thread-level states the cards are sorted and filtered by: the members' existing phases
/// gathered, not new states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemberFilter {
    #[default]
    All,
    Running,
    Failed,
    Unverified,
    Finished,
}

impl MemberFilter {
    pub const CHIPS: [Self; 5] = [
        Self::All,
        Self::Running,
        Self::Failed,
        Self::Unverified,
        Self::Finished,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Running => "Running",
            Self::Failed => "Failed",
            Self::Unverified => "Unverified",
            Self::Finished => "Finished",
        }
    }

    /// The chip a phase is counted under; never [`Self::All`].
    #[must_use]
    pub const fn of(phase: EvaluationMemberPhase) -> Self {
        match phase {
            EvaluationMemberPhase::Starting
            | EvaluationMemberPhase::RunningTrials
            | EvaluationMemberPhase::Reporting => Self::Running,
            EvaluationMemberPhase::Failed | EvaluationMemberPhase::FinishedWithoutReport => {
                Self::Failed
            }
            EvaluationMemberPhase::Unverified => Self::Unverified,
            EvaluationMemberPhase::Finished => Self::Finished,
        }
    }

    #[must_use]
    pub fn admits(self, phase: EvaluationMemberPhase) -> bool {
        self == Self::All || self == Self::of(phase)
    }

    /// Where a card goes in the grid: what runs first, then what failed, then what is unverified,
    /// then what finished.
    #[must_use]
    pub const fn rank(phase: EvaluationMemberPhase) -> u8 {
        match Self::of(phase) {
            Self::Running | Self::All => 0,
            Self::Failed => 1,
            Self::Unverified => 2,
            Self::Finished => 3,
        }
    }
}

/// A group that is still running re-reads itself while it is shown.
pub fn live_badge(ui: &mut Ui) -> Response {
    ui.horizontal(|ui| {
        status_dot(ui, palette().RUNNING);
        ui.label(muted("Live"));
    })
    .response
}

/// One part of a trial band: what a planned trial is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrialPart {
    Finished,
    Failed,
    Interrupted,
    Running,
    /// Unavailable or unverified: nothing is known about it.
    Unknown,
    /// Planned and not started.
    Queued,
}

/// The parts of a band in the order they are painted, as runs of equal parts: what each trial is
/// doing, the planned ones no count covers being queued. A count the planned number does not
/// cover still gets its parts. Runs, not one part per trial, because the counts come from files.
#[must_use]
pub fn trial_runs(trials: &EvaluationTrialCounts) -> Vec<(TrialPart, u64)> {
    let counted = [
        (TrialPart::Finished, u64::from(trials.finished)),
        (TrialPart::Failed, u64::from(trials.failed)),
        (TrialPart::Interrupted, u64::from(trials.interrupted)),
        (TrialPart::Running, u64::from(trials.running)),
        (
            TrialPart::Unknown,
            u64::from(trials.unverified) + u64::from(trials.unavailable),
        ),
    ];
    let mut runs: Vec<(TrialPart, u64)> = counted.into_iter().filter(|(_, n)| *n > 0).collect();
    let covered: u64 = runs.iter().map(|(_, n)| n).sum();
    let queued = u64::from(trials.planned).saturating_sub(covered);
    if queued > 0 {
        runs.push((TrialPart::Queued, queued));
    }
    runs
}

#[must_use]
pub fn trial_counts_text(trials: &EvaluationTrialCounts) -> String {
    let mut text = format!("{}/{} trials", trials.finished, trials.planned);
    for (count, word) in [
        (trials.running, "running"),
        (trials.failed, "failed"),
        (trials.interrupted, "interrupted"),
    ] {
        if count > 0 {
            text.push_str(&format!(" · {count} {word}"));
        }
    }
    text
}

const BAND_HEIGHT: f32 = 8.0;
const BAND_GAP: f32 = 2.0;
/// Up to this many trials, the band has a part for each.
const BAND_PARTS_MAX: u64 = 64;

/// The trials of a member as a row of parts, named by how many of them finished.
pub fn trial_band(ui: &mut Ui, width: f32, trials: &EvaluationTrialCounts) -> Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, BAND_HEIGHT), Sense::hover());
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::Label,
            true,
            format!("{} of {} trials finished", trials.finished, trials.planned),
        )
    });
    let runs = trial_runs(trials);
    let total: u64 = runs.iter().map(|(_, n)| n).sum();
    if total == 0 || !ui.is_rect_visible(rect) {
        return response;
    }
    // A few trials are drawn one by one with a gap; many are drawn as their runs, by share.
    let one_by_one = total <= BAND_PARTS_MAX;
    let segments: Vec<(TrialPart, u64)> = if one_by_one {
        runs.iter()
            .flat_map(|&(part, n)| std::iter::repeat_n((part, 1), n as usize))
            .collect()
    } else {
        runs
    };
    let gap = if one_by_one && (width - BAND_GAP * (total - 1) as f32) / total as f32 >= 2.0 {
        BAND_GAP
    } else {
        0.0
    };
    let room = width - gap * (segments.len() - 1) as f32;
    let palette = palette();
    let painter = ui.painter();
    let mut x = 0.0;
    for (part, n) in segments {
        let part_width = room * n as f32 / total as f32;
        let part_rect = Rect::from_min_size(
            rect.min + egui::vec2(x, 0.0),
            egui::vec2(part_width, BAND_HEIGHT),
        );
        x += part_width + gap;
        let radius = CornerRadius::same(2);
        let fill = match part {
            TrialPart::Finished => palette.SUCCESS,
            TrialPart::Failed => palette.ERROR_FG,
            TrialPart::Interrupted => palette.WARNING_FG,
            TrialPart::Running => palette.RUNNING,
            TrialPart::Unknown => palette.TEXT_MUTED.gamma_multiply(0.35),
            TrialPart::Queued => palette.SURFACE,
        };
        painter.rect_filled(part_rect, radius, fill);
        if part == TrialPart::Queued {
            painter.rect_stroke(
                part_rect,
                radius,
                Stroke::new(1.0, palette.BORDER),
                egui::StrokeKind::Inside,
            );
        }
    }
    response
}

/// What a member card shows; the screen fills it from the group's member summary.
pub struct MemberCard<'a> {
    pub title: &'a str,
    pub index: u32,
    pub phase: EvaluationMemberPhase,
    pub trials: &'a EvaluationTrialCounts,
    pub failure: Option<&'a str>,
    pub problems: u32,
    /// How the report and the replay stand, in words.
    pub artifacts: String,
    /// What the card says on hover: the ids that the title leaves out.
    pub ids: String,
}

/// One evaluated thread as a card `width` wide: its phase by a stripe, a mark and the badge, its
/// trials as a band. The whole card is the click target, named "title: phase".
pub fn member_card(ui: &mut Ui, width: f32, card: &MemberCard<'_>) -> Response {
    let tone = member_tone(card.phase);
    let id = ui.next_auto_id();
    let inner_width = (width - 2.0 * (SP_3 + 1.0)).max(0.0);
    let frame = surface_frame(palette().SURFACE_RAISED).show(ui, |ui| {
        ui.set_width(inner_width);
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                if member_is_active(card.phase) {
                    spinner_with(ui, 14.0, Some(tone));
                } else if let Some(glyph) = member_glyph(card.phase) {
                    phase_glyph::glyph(ui, glyph, tone);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(muted(format!("#{}", card.index + 1)));
                    ui.add(Label::new(RichText::new(card.title).strong()).truncate());
                });
            });
            member_badge_plain(ui, card.phase);
            trial_band(ui, inner_width, card.trials);
            ui.label(trial_counts_text(card.trials));
            if let Some(failure) = card.failure {
                ui.label(RichText::new(format!("Failed: {failure}")).color(palette().ERROR_FG));
            }
            if card.problems > 0 {
                ui.colored_label(
                    palette().WARNING_FG,
                    format!("{} artifact problems", card.problems),
                );
            }
            ui.label(muted(&card.artifacts));
        });
    });
    let rect = frame.response.rect;
    let response = ui.interact(rect, id, Sense::click());
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::Button,
            true,
            format!("{}: {}", card.title, member_phase_label(card.phase)),
        )
    });
    let painter = ui.painter();
    painter.rect_filled(
        Rect::from_min_size(rect.min, egui::vec2(CARD_STRIPE, rect.height())),
        CornerRadius::same(R_MD),
        tone,
    );
    if response.hovered() || response.has_focus() {
        painter.rect_stroke(
            rect,
            CornerRadius::same(R_MD),
            Stroke::new(
                if response.has_focus() { 2.0 } else { 1.0 },
                palette().ACCENT,
            ),
            egui::StrokeKind::Inside,
        );
    }
    // What the card leaves out of its face (the ids, what Unverified means) is its description
    // every frame, and its tooltip while the pointer or the keyboard focus is on it.
    let unverified = card.phase == EvaluationMemberPhase::Unverified;
    let about = if unverified {
        format!("{}\n{UNVERIFIED_HINT}", card.ids)
    } else {
        card.ids.clone()
    };
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_description(about);
    });
    let tooltip = if response.has_focus() {
        egui::Tooltip::for_widget(&response)
    } else {
        egui::Tooltip::for_enabled(&response)
    };
    tooltip.show(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.label(&card.ids);
        if unverified {
            ui.label(UNVERIFIED_HINT);
        }
    });
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

const CARD_STRIPE: f32 = 3.0;

/// The line mark of a member that is not running; the running ones carry a spinner.
const fn member_glyph(phase: EvaluationMemberPhase) -> Option<Glyph> {
    match phase {
        EvaluationMemberPhase::Finished => Some(Glyph::Check),
        EvaluationMemberPhase::Failed
        | EvaluationMemberPhase::FinishedWithoutReport
        | EvaluationMemberPhase::Unverified => Some(Glyph::Triangle),
        EvaluationMemberPhase::Starting
        | EvaluationMemberPhase::RunningTrials
        | EvaluationMemberPhase::Reporting => None,
    }
}

/// The color a member's phase is shown in, shared by its badge and its card.
#[must_use]
pub fn member_tone(phase: EvaluationMemberPhase) -> Color32 {
    phase_color(
        member_is_active(phase),
        matches!(
            phase,
            EvaluationMemberPhase::Failed | EvaluationMemberPhase::FinishedWithoutReport
        ),
        phase == EvaluationMemberPhase::Unverified,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };

    const GROUPS: [EvaluationGroupPhase; 5] = [
        EvaluationGroupPhase::Running,
        EvaluationGroupPhase::Finished,
        EvaluationGroupPhase::Incomplete,
        EvaluationGroupPhase::Unverified,
        EvaluationGroupPhase::Partial,
    ];
    const MEMBERS: [EvaluationMemberPhase; 7] = [
        EvaluationMemberPhase::Starting,
        EvaluationMemberPhase::RunningTrials,
        EvaluationMemberPhase::Reporting,
        EvaluationMemberPhase::Finished,
        EvaluationMemberPhase::FinishedWithoutReport,
        EvaluationMemberPhase::Failed,
        EvaluationMemberPhase::Unverified,
    ];

    #[test]
    fn every_phase_is_a_badge_named_by_its_word() {
        let mut harness = Harness::builder().allow_missing_glyphs().build_ui(|ui| {
            for phase in GROUPS {
                group_badge(ui, phase);
            }
            for phase in MEMBERS {
                member_badge(ui, phase);
            }
            problem_line(ui, problem_word(EvaluationProblemKind::TooLarge));
        });
        harness.run();
        for word in [
            "Running",
            "Incomplete",
            "Partial",
            "Starting",
            "Running trials",
            "Reporting",
            "Finished without a report",
            "Failed",
        ] {
            harness.get_by_label(word);
        }
        assert_eq!(harness.query_all_by_label("Finished").count(), 2);
        assert_eq!(harness.query_all_by_label("Unverified").count(), 2);
        harness.get_by_label("Artifact problem: too_large");
    }

    fn trials(planned: u32, finished: u32, running: u32, failed: u32) -> EvaluationTrialCounts {
        EvaluationTrialCounts {
            planned,
            queued: 0,
            running,
            finished,
            failed,
            interrupted: 1,
            unavailable: 0,
            unverified: 0,
        }
    }

    // Given: five planned trials, of which 2 finished, 1 failed, 1 was interrupted and 1 runs
    // When: the band and its counts are made
    // Then: the band is runs of equal parts in a fixed order covering the planned trials, however
    //       many there are, and the counts name what is not zero
    #[test]
    fn a_trial_band_is_runs_covering_the_planned_trials() {
        let counts = trials(5, 2, 1, 1);
        assert_eq!(
            trial_runs(&counts),
            [
                (TrialPart::Finished, 2),
                (TrialPart::Failed, 1),
                (TrialPart::Interrupted, 1),
                (TrialPart::Running, 1),
            ]
        );
        let huge = EvaluationTrialCounts {
            planned: u32::MAX,
            ..counts
        };
        assert_eq!(trial_runs(&huge).len(), 5);
        assert_eq!(
            trial_counts_text(&counts),
            "2/5 trials · 1 running · 1 failed · 1 interrupted"
        );
        let waiting = EvaluationTrialCounts {
            interrupted: 0,
            ..trials(3, 1, 0, 0)
        };
        assert_eq!(
            trial_runs(&waiting),
            [(TrialPart::Finished, 1), (TrialPart::Queued, 2)]
        );
        assert_eq!(trial_counts_text(&waiting), "1/3 trials");
    }

    // Given: every member phase
    // When: it is counted under a chip and ranked
    // Then: the chips only gather the existing phases, and what runs comes before what finished
    #[test]
    fn the_chips_gather_the_existing_phases_and_rank_the_running_first() {
        for phase in MEMBERS {
            let chip = MemberFilter::of(phase);
            assert_ne!(chip, MemberFilter::All);
            assert!(MemberFilter::All.admits(phase) && chip.admits(phase));
            let others = MemberFilter::CHIPS[1..].iter().filter(|c| c.admits(phase));
            assert_eq!(others.count(), 1, "{phase:?}");
        }
        let ranks: Vec<u8> = [
            EvaluationMemberPhase::Reporting,
            EvaluationMemberPhase::FinishedWithoutReport,
            EvaluationMemberPhase::Unverified,
            EvaluationMemberPhase::Finished,
        ]
        .map(MemberFilter::rank)
        .to_vec();
        assert!(ranks.windows(2).all(|pair| pair[0] < pair[1]), "{ranks:?}");
    }

    fn card_harness(
        phase: EvaluationMemberPhase,
        failure: Option<&'static str>,
    ) -> Harness<'static> {
        let counts = trials(4, 1, 0, 0);
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(400.0, 300.0))
            .build_ui(move |ui| {
                let card = MemberCard {
                    title: "Docs ledger",
                    index: 0,
                    phase,
                    trials: &counts,
                    failure,
                    problems: 0,
                    artifacts: "Report: missing · Replay: missing".into(),
                    ids: "thread thr-a\nmember m-a".into(),
                };
                member_card(ui, 260.0, &card);
            });
        harness.run_steps(2);
        harness
    }

    // Given: an unverified card
    // When: the pointer is on it, or it is focused with the keyboard
    // Then: one tooltip holds both the ids and what Unverified means, the ids are its accessible
    //       description, and focus draws the accent outline that hover draws
    #[test]
    fn a_card_says_its_ids_and_what_unverified_means_in_one_tooltip_and_shows_focus() {
        let card = "Docs ledger: Unverified";
        let mut harness = card_harness(EvaluationMemberPhase::Unverified, None);
        harness.get_by_label(card).hover();
        harness.run_steps(6);
        harness.get_by_label("thread thr-a\nmember m-a");
        harness.get_by_label(UNVERIFIED_HINT);
        assert_eq!(
            harness.get_by_label(card).accesskit_node().description(),
            Some(format!("thread thr-a\nmember m-a\n{UNVERIFIED_HINT}"))
        );

        let mut harness = card_harness(EvaluationMemberPhase::Unverified, None);
        assert!(!has_accent_outline(&harness, 2.0));
        harness.get_by_label(card).focus();
        harness.event(egui::Event::PointerGone);
        harness.run_steps(6);
        harness.get_by_label("thread thr-a\nmember m-a");
        harness.get_by_label(UNVERIFIED_HINT);
        assert!(has_accent_outline(&harness, 2.0));
    }

    fn has_accent_outline(harness: &Harness<'_>, width: f32) -> bool {
        fn found(shape: &egui::Shape, wanted: Stroke) -> bool {
            match shape {
                egui::Shape::Rect(rect) => rect.stroke == wanted,
                egui::Shape::Vec(shapes) => shapes.iter().any(|shape| found(shape, wanted)),
                _ => false,
            }
        }
        let wanted = Stroke::new(width, palette().ACCENT);
        harness
            .output()
            .shapes
            .iter()
            .any(|clipped| found(&clipped.shape, wanted))
    }

    // Given: a failed card with a reason longer than the card is wide
    // When: it is drawn
    // Then: the reason wraps over lines, so the whole text is on the face and needs no hover
    #[test]
    fn a_long_failure_reason_wraps_on_the_card() {
        let short = card_harness(EvaluationMemberPhase::Failed, Some("exit 1"));
        let long_text = "verify command exited 1 after the candidate changed the routing table and the retry budget ran out";
        let long = card_harness(EvaluationMemberPhase::Failed, Some(long_text));
        let short_height = short.get_by_label("Failed: exit 1").rect().height();
        let long_label = format!("Failed: {long_text}");
        let long_height = long.get_by_label(&long_label).rect().height();
        assert!(long_height > short_height * 1.5);
    }

    #[test]
    fn an_unverified_member_explains_itself_on_hover() {
        let mut harness = Harness::builder().allow_missing_glyphs().build_ui(|ui| {
            member_badge(ui, EvaluationMemberPhase::Unverified);
        });
        harness.run();
        harness.get_by_label("Unverified").hover();
        harness.run();
        harness.get_by_label(UNVERIFIED_HINT);
    }
}
