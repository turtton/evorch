//! The groups as rows, and what a row is drawn from.
//!
//! A row is made from what the list said of its group, and, for the group that is open, from
//! what its detail says, when that was read after the list was. Neither is changed: the list
//! keeps what the core sent (revision included), and the detail keeps what it sent. Which of the
//! two a row shows is decided when it is drawn ([`EvaluationFeature::row_view`]).
use chrono::{DateTime, Utc};

use super::layout::{LIST_WIDTH, RAIL_WIDTH};
use super::{EvaluationFeature, Go};
use crate::core_client::features::diagnostics::read::{Phase, phase_label};
use crate::core_client::features::layout::{
    ListWindow, Tail, TailAction, following, list_area, list_tail, row_pitch,
};
use crate::format;
use crate::panes::evaluation_widgets::{
    GroupProgress, GroupRow, GroupRowBody, group_phase_label, group_row, group_tone, problem_line,
    problem_word,
};
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::{SP_1, SP_2, palette};
use crate::theme::widgets::{accessible, empty_state, icon_button};
use workbench_protocol::{
    ids::EvaluationGroupId,
    management::ArtifactPresence,
    namespaces::evaluation::{
        EvaluationGroupDetail, EvaluationGroupPhase, EvaluationGroupSummary,
        EvaluationMemberCounts, EvaluationProblemKind, EvaluationTrialCounts,
    },
};

/// What is counted of an open group's detail once, when it is taken: its threads by state, their
/// trials summed, and the threads the core left out. The same sums the core makes for the list
/// ([`EvaluationMemberCounts::add`], [`EvaluationTrialCounts::add`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DetailFacts {
    pub members: EvaluationMemberCounts,
    pub trials: EvaluationTrialCounts,
    pub not_read: u32,
}

impl DetailFacts {
    pub(super) fn of(detail: &EvaluationGroupDetail) -> Self {
        let mut members = EvaluationMemberCounts::default();
        let mut trials = EvaluationTrialCounts::default();
        for member in &detail.members {
            members.add(member.phase);
            trials.add(&member.trials);
        }
        Self {
            members,
            trials,
            not_read: detail.members_omitted,
        }
    }
}

/// What a row shows of its group, from the list's summary or from the open group's detail.
pub(super) struct RowView<'a> {
    pub presence: ArtifactPresence,
    pub problem: Option<EvaluationProblemKind>,
    pub phase: Option<EvaluationGroupPhase>,
    pub started_at: Option<&'a str>,
    pub finished_at: Option<&'a str>,
    pub members_total: Option<u32>,
    pub member_counts: Option<EvaluationMemberCounts>,
    pub trial_counts: Option<&'a EvaluationTrialCounts>,
    /// Threads of the group that no state is known of.
    pub not_read: Option<u32>,
}

impl<'a> RowView<'a> {
    fn of_summary(summary: &'a EvaluationGroupSummary) -> Self {
        let not_read = summary
            .member_counts
            .zip(summary.members_total)
            .map(|(counts, total)| total.saturating_sub(counts.counted()));
        Self {
            presence: summary.presence,
            problem: summary.problem,
            phase: summary.phase,
            started_at: summary.started_at.as_deref(),
            finished_at: summary.finished_at.as_deref(),
            members_total: summary.members_total,
            member_counts: summary.member_counts,
            trial_counts: summary.trial_counts.as_ref(),
            not_read,
        }
    }

    fn of_detail(detail: &'a EvaluationGroupDetail, facts: &'a DetailFacts) -> Self {
        Self {
            presence: ArtifactPresence::Present,
            problem: None,
            phase: Some(detail.phase),
            started_at: Some(&detail.started_at),
            finished_at: detail.finished_at.as_deref(),
            members_total: Some(detail.members_total),
            member_counts: Some(facts.members),
            trial_counts: Some(&facts.trials),
            not_read: Some(facts.not_read),
        }
    }
}

/// A word of time for a group's row: how long a running group has run, how long a finished one
/// took, else how long ago it started. A time that cannot be read is shown as it was written.
pub(super) fn group_time_text(
    started: Option<&str>,
    finished: Option<&str>,
    running: bool,
    now: DateTime<Utc>,
) -> String {
    let parse = |text: &str| {
        DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|at| at.with_timezone(&Utc))
    };
    let Some(start) = started.and_then(parse) else {
        return started.unwrap_or("—").to_owned();
    };
    let span = |end: DateTime<Utc>| (end - start).to_std().unwrap_or_default();
    if running {
        return format!("running {}", format::duration(span(now)));
    }
    match finished.and_then(parse) {
        Some(end) => format!("took {}", format::duration(span(end))),
        None => format::time_ago(span(now)),
    }
}

impl EvaluationFeature {
    /// The number the next read that is begun carries. It only grows, so a restart of the
    /// session does not make an older read look newer than one made after it.
    pub(super) fn next_read_order(&mut self) -> u64 {
        self.read_order += 1;
        self.read_order
    }

    /// What `summary`'s row shows. The open group's row is made from its detail when the detail
    /// was begun after the list the row came from; every other row, and a row whose list is
    /// newer than the detail (a group that has since become missing or unusable included), is
    /// made from its summary as it was received.
    pub(super) fn row_view<'a>(&'a self, summary: &'a EvaluationGroupSummary) -> RowView<'a> {
        if self.selected.as_ref() == Some(&summary.group)
            && let Some(detail) = self
                .group
                .as_ref()
                .filter(|detail| detail.group == summary.group)
            && let Some(facts) = self.detail_facts.as_ref()
            && self.detail_order > self.list_order
        {
            return RowView::of_detail(detail, facts);
        }
        RowView::of_summary(summary)
    }

    /// The groups as rows `width` wide. `highlight` marks the open group's row. Returns the
    /// group pressed and what the end of the list asked for.
    fn group_rows(
        &self,
        ui: &mut egui::Ui,
        window: &mut ListWindow,
        highlight: bool,
    ) -> (Option<EvaluationGroupId>, TailAction) {
        let mut open = None;
        let pitch = row_pitch(ui, 2);
        let shown = window.visible(self.groups.len(), pitch);
        let ready = self.list_read.phase() == &Phase::Ready;
        let reading = self.list_read.phase() == &Phase::Waiting
            || self.more_requested
            || self
                .pending
                .values()
                .any(|pending| matches!(pending, super::Pending::List { .. }));
        let tail = Tail {
            unshown: shown < self.groups.len(),
            more: self.next_cursor.is_some() && ready,
            reading: reading && !self.list_in_place && !self.groups.is_empty(),
            finished: ready && !self.groups.is_empty(),
            ..Tail::default()
        };
        let followed = self.omitted > 0 || self.scan_truncated;
        let follows: &[&str] = if followed {
            &["evaluation-groups"]
        } else {
            &[]
        };
        let groups = &self.groups[..shown];
        let now = Utc::now();
        let mut action = TailAction::None;
        list_area(ui, "evaluation-groups", follows, Some(window), |ui| {
            for group in groups {
                ui.push_id(group.group.as_str(), |ui| {
                    let view = self.row_view(group);
                    let time = group_time_text(
                        view.started_at,
                        view.finished_at,
                        view.phase == Some(EvaluationGroupPhase::Running),
                        now,
                    );
                    let progress = view.member_counts.map(|counts| GroupProgress {
                        finished: counts.finished,
                        total: view.members_total.unwrap_or(0),
                        failed: counts.failed,
                        not_read: view.not_read.unwrap_or(0),
                    });
                    let body = match (view.presence, view.phase) {
                        (ArtifactPresence::Present, Some(phase)) => GroupRowBody::Present {
                            phase,
                            trials: view.trial_counts,
                            progress,
                            time: &time,
                        },
                        (ArtifactPresence::Missing, _) => GroupRowBody::Missing,
                        _ => GroupRowBody::Problem(view.problem.map_or("unusable", problem_word)),
                    };
                    let row = GroupRow {
                        id: group.group.as_str(),
                        body,
                        selected: highlight && self.selected.as_ref() == Some(&group.group),
                    };
                    let width = ui.available_width();
                    if group_row(ui, width, &row).clicked() {
                        open = Some(group.group.clone());
                    }
                });
            }
            action = list_tail(ui, &tail);
        });
        if followed {
            following(ui, "evaluation-groups", |ui| {
                if self.omitted > 0 {
                    ui.label(muted(format!("{} older groups not listed", self.omitted)));
                }
                if self.scan_truncated {
                    ui.label(muted(
                        "The groups directory is larger than what was scanned.",
                    ));
                }
            });
        }
        (open, action)
    }

    /// The groups: what could not be listed, the rows, and the way to the next ones. `highlight`
    /// marks the open group beside the list. Returns the group pressed.
    pub(super) fn group_list(&mut self, ui: &mut egui::Ui, highlight: bool) -> Option<Go> {
        if let Some(problem) = self.list_problem {
            problem_line(ui, problem_word(problem));
        }
        if self.list_read.phase() == &Phase::Ready
            && self.groups.is_empty()
            && self.list_problem.is_none()
        {
            empty_state(
                ui,
                "No evaluations yet",
                "Evaluations the Evaluator starts appear here with their progress and reports.",
                None,
            );
            return None;
        }
        // The window is lent to the list while the rows borrow the screen.
        let mut window = std::mem::take(&mut self.window);
        let (open, action) = self.group_rows(ui, &mut window, highlight);
        self.window = window;
        match action {
            TailAction::Reveal => self.window.reveal(row_pitch(ui, 2)),
            TailAction::Next => self.more_requested = true,
            TailAction::Retry | TailAction::None => {}
        }
        open.map(Go::Group)
    }

    /// Offers to read the groups again while the last read of them failed. What the person asks
    /// for is read wherever the list is scrolled to.
    pub(super) fn list_retry(&mut self, ui: &mut egui::Ui) {
        if matches!(self.list_read.phase(), Phase::Failed(_)) && ui.button("Retry").clicked() {
            self.list_retry_due = true;
        }
    }

    /// The column of groups beside what is opened: what is said of reading them, and the rows.
    pub(super) fn list_column(&mut self, ui: &mut egui::Ui) -> Option<Go> {
        ui.set_width(LIST_WIDTH);
        ui.horizontal_wrapped(|ui| {
            if !(self.list_in_place && self.list_read.phase() == &Phase::Waiting) {
                phase_label(ui, self.list_read.phase());
            }
            self.list_retry(ui);
        });
        self.group_list(ui, true)
    }

    /// The groups shrunk to a rail: the button that opens them over the page, and a dot of the
    /// color of each group's row, made from the same [`Self::row_view`]. Returns the group
    /// whose dot was pressed.
    pub(super) fn rail_column(&mut self, ui: &mut egui::Ui) -> Option<Go> {
        ui.set_width(RAIL_WIDTH);
        let (icon, name) = if self.rail_open {
            (icons::CARET_DOUBLE_LEFT, "Hide groups")
        } else {
            (icons::CARET_DOUBLE_RIGHT, "Show groups")
        };
        if icon_button(ui, icon, name).clicked() {
            self.rail_open = !self.rail_open;
        }
        ui.separator();
        let mut open = None;
        egui::ScrollArea::vertical()
            .id_salt("evaluation-rail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for group in &self.groups {
                    let view = self.row_view(group);
                    let selected = self.selected.as_ref() == Some(&group.group);
                    if group_dot(ui, group.group.as_str(), &view, selected).clicked() {
                        open = Some(group.group.clone());
                    }
                }
            });
        open.map(Go::Group)
    }

    /// The rows of the groups laid over the page, from the rail's button: one pressed, a press
    /// outside them and the button again close them. Returns the group pressed.
    pub(super) fn groups_overlay(
        &mut self,
        ui: &mut egui::Ui,
        rail: egui::Rect,
        height: f32,
    ) -> Option<Go> {
        let at = egui::pos2(rail.max.x + SP_2, rail.min.y);
        let area = egui::Area::new(egui::Id::unique("evaluation-groups-overlay"))
            .order(egui::Order::Foreground)
            .fixed_pos(at)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style())
                    .show(ui, |ui| {
                        ui.set_max_height(height);
                        self.list_column(ui)
                    })
                    .inner
            });
        let go = area.inner;
        let pressed_outside = ui.ctx().input(|input| {
            input.pointer.any_pressed()
                && input
                    .pointer
                    .interact_pos()
                    .is_some_and(|pos| !area.response.rect.contains(pos) && !rail.contains(pos))
        });
        if go.is_some() || pressed_outside {
            self.rail_open = false;
        }
        go
    }
}

/// The side of the dot a group is shown by in the rail.
const DOT_SIDE: f32 = 24.0;

/// A group as a dot in the rail: the color its row's mark has, ringed when the group is open. It
/// is named "Open id: phase"; a group whose record is missing is not one that can be pressed.
fn group_dot(ui: &mut egui::Ui, id: &str, view: &RowView<'_>, selected: bool) -> egui::Response {
    let palette = palette();
    let (tone, word) = match (view.presence, view.phase) {
        (ArtifactPresence::Present, Some(phase)) => (group_tone(phase), group_phase_label(phase)),
        (ArtifactPresence::Missing, _) => (palette.TEXT_MUTED, "record missing"),
        _ => (palette.WARNING_FG, "artifact problem"),
    };
    let clickable = view.presence != ArtifactPresence::Missing;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(RAIL_WIDTH - 2.0 * SP_1, DOT_SIDE),
        if clickable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    accessible(&response, &format!("Open {id}: {word}"));
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, egui::CornerRadius::same(4), palette.ACTIVE_ROW);
    } else if clickable && response.hovered() {
        painter.rect_filled(rect, egui::CornerRadius::same(4), palette.HOVER_ROW);
    }
    painter.circle_filled(rect.center(), 5.0, tone);
    if selected {
        painter.circle_stroke(rect.center(), 8.0, egui::Stroke::new(1.5, palette.ACCENT));
    }
    if response.has_focus() {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(4),
            egui::Stroke::new(2.0, palette.ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    response.on_hover_text(format!("{id}: {word}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    // Given: a group's start, its end and the time now
    // When: the word of time is made
    // Then: a running group says how long it has run, a finished one how long it took, one with
    //       no end how long ago it started, and a time that cannot be read is shown as written
    #[test]
    fn a_groups_time_is_how_long_it_ran_took_or_started_ago() {
        let start = "2026-10-20T00:00:00.000Z";
        let now = at("2026-10-20T00:12:34Z");
        assert_eq!(
            group_time_text(Some(start), None, true, now),
            "running 12m 34s"
        );
        assert_eq!(
            group_time_text(Some(start), Some("2026-10-20T01:30:00Z"), false, now),
            "took 1h 30m"
        );
        assert_eq!(
            group_time_text(Some(start), None, false, now),
            "12m 34s ago"
        );
        assert_eq!(
            group_time_text(Some("2026-10-20"), None, false, now),
            "2026-10-20"
        );
        assert_eq!(group_time_text(None, None, false, now), "—");
        let later = at("2026-10-19T00:00:00Z");
        assert_eq!(group_time_text(Some(start), None, false, later), "just now");
    }
}
