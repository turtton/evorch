//! What the core client's evaluation feature draws for a trial: its card, the summary of one trial,
//! the rows of its conversation and the badge of a group's completion notice.
//!
//! Pure over egui, the theme and protocol types: nothing here reads a file or asks the core.

use egui::{
    Align, Color32, CornerRadius, Label, Layout, Rect, Response, RichText, Role, Sense, Stroke, Ui,
    WidgetInfo,
};
use workbench_protocol::namespaces::evaluation::{
    EvaluationChangedFile, EvaluationGroupNotice, EvaluationNoticeThread, EvaluationProblemKind,
    EvaluationRunLine, EvaluationRunStatus, EvaluationTranscriptKind, EvaluationTrialState,
    EvaluationTrialSummary,
};

use workbench_protocol::management::ArtifactPresence;

use super::evaluation_widgets::{problem_line, problem_word};
use super::phase_glyph::{self, Glyph};
use crate::theme::text::medium;
use crate::theme::text::{h4, muted};
use crate::theme::tokens::{FONT_BADGE, R_MD, R_PILL, SP_1, SP_2, SP_3, palette};
use crate::theme::widgets::{spinner_with, surface_frame};

/// The word a trial is shown with: the trial's own while it runs or has no result, the run's
/// result once it has one. No state is new: each is one the protocol already has.
#[must_use]
pub const fn trial_state_word(
    state: EvaluationTrialState,
    status: Option<EvaluationRunStatus>,
) -> &'static str {
    match (state, status) {
        (EvaluationTrialState::Queued, _) => "Queued",
        (EvaluationTrialState::Running, _) => "Running",
        (EvaluationTrialState::Interrupted, _) => "Interrupted",
        (EvaluationTrialState::Unavailable, _) => "Unavailable",
        (EvaluationTrialState::Unverified, _) => "Unverified",
        (_, Some(EvaluationRunStatus::Completed)) => "Completed",
        (_, Some(EvaluationRunStatus::Incomplete)) => "Incomplete",
        (_, Some(EvaluationRunStatus::Failed)) => "Failed",
        (_, Some(EvaluationRunStatus::PrepareFailed)) => "Prepare failed",
        (EvaluationTrialState::Finished, None) => "Finished",
        (EvaluationTrialState::Failed, None) => "Failed",
    }
}

/// Whether a trial's own process may still be writing its conversation: its state is the one
/// that follows the live conversation and has no summary yet.
#[must_use]
pub const fn trial_is_running(state: EvaluationTrialState) -> bool {
    matches!(state, EvaluationTrialState::Running)
}

/// The color a trial is shown in, by its word.
#[must_use]
pub fn trial_tone(state: EvaluationTrialState, status: Option<EvaluationRunStatus>) -> Color32 {
    let palette = palette();
    match trial_state_word(state, status) {
        "Running" => palette.RUNNING,
        "Completed" | "Finished" => palette.SUCCESS,
        "Failed" | "Prepare failed" => palette.ERROR_FG,
        "Queued" => palette.TEXT_MUTED,
        _ => palette.WARNING_FG,
    }
}

/// A count of tokens in a few characters: `812`, `4.2k`, `182k`, `1.3M`.
#[must_use]
pub fn format_tokens(tokens: u64) -> String {
    match tokens {
        0..=999 => tokens.to_string(),
        1_000..=9_999 => format!("{:.1}k", tokens as f64 / 1_000.0),
        10_000..=999_999 => format!("{}k", (tokens + 500) / 1_000),
        _ => format!("{:.1}M", tokens as f64 / 1_000_000.0),
    }
}

/// A duration the way a person reads it: `41s`, `6m 12s`, `1h 03m`.
#[must_use]
pub fn format_duration(ms: u64) -> String {
    let seconds = ms / 1_000;
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3_600, seconds % 3_600 / 60),
    }
}

/// What a trial card shows; the screen fills it from the trial's list entry.
pub struct TrialCardView<'a> {
    /// `baseline #2`: the name the card is told by.
    pub title: &'a str,
    pub state: EvaluationTrialState,
    pub outcome: Option<&'a EvaluationRunLine>,
    /// The agent's tokens: the final count, or the ledger's so far for a trial that runs.
    pub tokens: Option<u64>,
    pub started_at: Option<&'a str>,
    /// Files of the trial that were there and unusable.
    pub problems: usize,
    /// The trial that is open beside the cards.
    pub selected: bool,
}

fn status_of(card: &TrialCardView<'_>) -> Option<EvaluationRunStatus> {
    card.outcome.map(|line| line.status)
}

/// The numbers line of a card: what the trial used, as far as it is known.
#[must_use]
pub fn trial_numbers(card: &TrialCardView<'_>) -> String {
    let mut parts = Vec::new();
    if let Some(line) = card.outcome {
        parts.push(turns_text(line));
    }
    if let Some(tokens) = card.tokens {
        let suffix = if trial_is_running(card.state) {
            " tokens so far"
        } else {
            " tokens"
        };
        parts.push(format!("{}{suffix}", format_tokens(tokens)));
    }
    if let Some(line) = card.outcome {
        parts.push(format!("{} tool calls", line.tool_calls));
        parts.push(format_duration(line.elapsed_ms));
    }
    parts.join(" · ")
}

/// The turns of a finished card, which its numbers line starts with.
fn turns_text(line: &EvaluationRunLine) -> String {
    match line.user_turns {
        1 => "1 turn".to_owned(),
        turns => format!("{turns} turns"),
    }
}

/// What the verify command said of a finished trial, when one ran: it is told apart from the
/// state word, because a trial that completed can still fail its verify.
#[must_use]
pub fn verify_word(line: &EvaluationRunLine) -> Option<&'static str> {
    line.verification_passed.map(|passed| {
        if passed {
            "verify passed"
        } else {
            "verify failed"
        }
    })
}

const CARD_STRIPE: f32 = 3.0;

/// One trial as a card `width` wide: its state by a stripe, a mark and a word, then what it used.
/// The whole card is the click target, named "title: word".
pub fn trial_card(ui: &mut Ui, width: f32, card: &TrialCardView<'_>) -> Response {
    let status = status_of(card);
    let tone = trial_tone(card.state, status);
    let word = trial_state_word(card.state, status);
    let id = ui.next_auto_id();
    let inner_width = (width - 2.0 * (SP_3 + 1.0)).max(0.0);
    let numbers = trial_numbers(card);
    let fill = if card.selected {
        palette().ACTIVE_ROW
    } else {
        palette().SURFACE_RAISED
    };
    let frame = surface_frame(fill).show(ui, |ui| {
        ui.set_width(inner_width);
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                if trial_is_running(card.state) {
                    spinner_with(ui, 14.0, Some(tone));
                } else if let Some(glyph) = trial_glyph(card.state, status) {
                    phase_glyph::glyph(ui, glyph, tone);
                }
                ui.add(Label::new(RichText::new(card.title).strong()).truncate());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    state_pill(ui, word, tone);
                });
            });
            if !numbers.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(numbers.as_str());
                    if let Some(word) = card.outcome.and_then(verify_word) {
                        if card.outcome.and_then(|line| line.verification_passed) == Some(false) {
                            ui.label(muted(word).color(palette().ERROR_FG));
                        } else {
                            ui.label(muted(word));
                        }
                    }
                });
            }
            if trial_is_running(card.state)
                && let Some(started) = card.started_at
            {
                ui.label(muted(format!("Started {started}")));
            }
            if let Some(line) = card.outcome
                && !line.reason.is_empty()
                && !matches!(line.status, EvaluationRunStatus::Completed)
            {
                ui.label(RichText::new(&line.reason).color(palette().ERROR_FG));
            }
            if card.problems > 0 {
                ui.colored_label(
                    palette().WARNING_FG,
                    format!("{} artifact problems", card.problems),
                );
            }
        });
    });
    let rect = frame.response.rect;
    let response = ui.interact(rect, id, Sense::click());
    response
        .widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("{}: {word}", card.title)));
    let painter = ui.painter();
    painter.rect_filled(
        Rect::from_min_size(rect.min, egui::vec2(CARD_STRIPE, rect.height())),
        CornerRadius::same(R_MD),
        tone,
    );
    if card.selected || response.hovered() || response.has_focus() {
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
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

const fn trial_glyph(
    state: EvaluationTrialState,
    status: Option<EvaluationRunStatus>,
) -> Option<Glyph> {
    match (state, status) {
        (EvaluationTrialState::Queued | EvaluationTrialState::Running, _) => None,
        (EvaluationTrialState::Finished, Some(EvaluationRunStatus::Completed) | None) => {
            Some(Glyph::Check)
        }
        _ => Some(Glyph::Triangle),
    }
}

/// A word in a pill of the given tone, the way a state badge is drawn.
pub fn state_pill(ui: &mut Ui, word: &str, tone: Color32) -> Response {
    crate::theme::widgets::badge(ui, word, palette().CANVAS, tone)
}

// ---- the group's completion notice -------------------------------------------------------------

const RESULTS_KEPT: &str = "The results are kept in each evaluation's report.";

/// What the badge of a group's notice says and does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeBadge {
    /// The one word on the badge.
    pub word: &'static str,
    /// The badge is drawn in the warning tone (the Evaluator was not told, or the record is bad).
    pub warn: bool,
    /// The lines of the detail, shown on hover and on keyboard focus.
    pub lines: Vec<String>,
    /// Pressing the badge opens the run that was told.
    pub opens_run: bool,
}

/// The badge of a notice; `run_name` is what the told run is called, when it is known, and
/// `thread_loaded` is whether this window knows the told run's thread, which a run tab needs.
#[must_use]
pub fn notice_badge_of(
    notice: &EvaluationGroupNotice,
    run_name: Option<&str>,
    thread_loaded: bool,
) -> NoticeBadge {
    match notice {
        EvaluationGroupNotice::Delivered { run, thread } => {
            let (lines, opens_run) = match thread {
                EvaluationNoticeThread::Found { .. } if !thread_loaded => (
                    vec![format!(
                        "Notified run {run}. Its thread is not loaded in this window, so it cannot \
                         be opened."
                    )],
                    false,
                ),
                EvaluationNoticeThread::Found { .. } => (
                    vec![
                        format!("Notified {}", run_name.unwrap_or("the run")),
                        "Open run".to_owned(),
                    ],
                    true,
                ),
                EvaluationNoticeThread::NotRecorded => (
                    vec![format!(
                        "Notified run {run}. Its thread is no longer recorded, so it cannot be \
                         opened."
                    )],
                    false,
                ),
                EvaluationNoticeThread::Unavailable => (
                    vec![format!(
                        "Notified run {run}. Its thread could not be looked up. Use Refresh to \
                         try again."
                    )],
                    false,
                ),
            };
            NoticeBadge {
                word: "Notified",
                warn: false,
                lines,
                opens_run,
            }
        }
        EvaluationGroupNotice::HostStopped => NoticeBadge {
            word: "Not notified",
            warn: true,
            lines: vec!["evorch stopped first.".to_owned(), RESULTS_KEPT.to_owned()],
            opens_run: false,
        },
        EvaluationGroupNotice::NotDelivered { reason } => NoticeBadge {
            word: "Not notified",
            warn: true,
            lines: vec![reason.clone(), RESULTS_KEPT.to_owned()],
            opens_run: false,
        },
        EvaluationGroupNotice::Unrecognized { text } => NoticeBadge {
            word: "Notice unreadable",
            warn: true,
            lines: vec![format!(
                "The notice record cannot be read: {text}. {RESULTS_KEPT}"
            )],
            opens_run: false,
        },
    }
}

/// The one-word badge of a notice. It can be focused, so the detail is on hover and on keyboard
/// focus alike; when the told run can be opened, the badge is the button that opens it, by the
/// pointer or by Enter and Space.
pub fn notice_badge(ui: &mut Ui, badge: &NoticeBadge) -> Response {
    let tone = if badge.warn {
        palette().WARNING_FG
    } else {
        palette().SUCCESS
    };
    let galley = egui::WidgetText::from(medium(badge.word).size(FONT_BADGE)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    let pad = SP_1 + 2.0;
    let sense = if badge.opens_run {
        Sense::click()
    } else {
        Sense::focusable_noninteractive()
    };
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(galley.size().x + 2.0 * pad, galley.size().y),
        sense,
    );
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(R_PILL), tone);
        painter.galley(rect.min + egui::vec2(pad, 0.0), galley, palette().CANVAS);
    }
    let detail = badge.lines.join("\n");
    let kind = if badge.opens_run {
        Role::Button
    } else {
        Role::Label
    };
    response.widget_info(|| WidgetInfo::labeled(kind, true, badge.word));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_description(detail.clone());
    });
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(R_PILL),
            Stroke::new(2.0, palette().ACCENT),
            egui::StrokeKind::Outside,
        );
    }
    let tooltip = if response.has_focus() {
        egui::Tooltip::for_widget(&response)
    } else {
        egui::Tooltip::for_enabled(&response)
    };
    tooltip.show(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        for line in &badge.lines {
            ui.label(line);
        }
    });
    if badge.opens_run {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

// ---- the summary of one trial ------------------------------------------------------------------

/// What pressing something in the summary asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryAction {
    /// "Open the report": the thread's page, where the report is shown.
    OpenReport,
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(SP_2);
    ui.label(muted(title.to_uppercase()).strong());
}

fn fact(ui: &mut Ui, name: &str, value: String) {
    ui.horizontal_wrapped(|ui| {
        ui.label(muted(name));
        ui.label(value);
    });
}

fn change_text(file: &EvaluationChangedFile) -> String {
    let counts = if file.binary {
        " (binary)".to_owned()
    } else {
        match (file.added, file.removed) {
            (Some(added), Some(removed)) => format!(" (+{added} −{removed})"),
            _ => String::new(),
        }
    };
    format!("{}{counts}", file.path)
}

fn artifact_problem(ui: &mut Ui, what: &str, problem: Option<EvaluationProblemKind>) {
    if let Some(problem) = problem {
        problem_line(ui, &format!("{what}: {}", problem_word(problem)));
    }
}

/// The summary of one trial: the result, its numbers, the verify command, the checks, the files
/// it changed, what was blocked and pushed, and what the report says. Each part says if its file
/// is missing or unusable. `running` is a trial that has no result yet.
pub fn trial_summary(
    ui: &mut Ui,
    summary: &EvaluationTrialSummary,
    running: bool,
) -> Option<SummaryAction> {
    let mut action = None;
    ui.label(h4("Result"));
    match &summary.result {
        Some(result) => {
            let line = &result.line;
            let word = trial_state_word(EvaluationTrialState::Finished, Some(line.status));
            let reason = if line.reason.is_empty() {
                String::new()
            } else {
                format!(" · {}", line.reason)
            };
            ui.label(format!("{word}{reason}"));
            ui.horizontal_wrapped(|ui| {
                fact(ui, "Time", format_duration(line.elapsed_ms));
                fact(ui, "User turns", line.user_turns.to_string());
                fact(ui, "Tokens", format_tokens(line.tokens));
                fact(ui, "Tool calls", line.tool_calls.to_string());
            });
            match &summary.reported {
                Some(reported) => {
                    let partial = if reported.cost_complete {
                        ""
                    } else {
                        " (partial)"
                    };
                    fact(
                        ui,
                        "Cost",
                        format!("${:.2}{partial}", reported.cost_micro_usd as f64 / 1e6),
                    );
                }
                None => fact(ui, "Cost", "after the report".to_owned()),
            }
        }
        None => {
            if running {
                ui.label(muted("The result is written when the run ends."));
            } else if summary.outcome_problem.is_none() {
                ui.label(muted("This run left no result."));
            }
            artifact_problem(ui, "Result", summary.outcome_problem);
        }
    }
    if let Some(result) = &summary.result {
        section(ui, "Verify");
        match &result.verification {
            Some(verify) => {
                let outcome = if verify.timed_out {
                    "Timed out".to_owned()
                } else if verify.passed {
                    "Passed".to_owned()
                } else {
                    match verify.exit_code {
                        Some(code) => format!("Failed (exit {code})"),
                        None => "Failed".to_owned(),
                    }
                };
                ui.label(format!(
                    "{outcome} · {} · {}",
                    verify.command,
                    format_duration(verify.elapsed_ms)
                ));
                if let Some(error) = &verify.error {
                    ui.colored_label(palette().ERROR_FG, error);
                }
                for (name, tail) in [
                    ("Output", &verify.stdout_tail),
                    ("Errors", &verify.stderr_tail),
                ] {
                    if !tail.is_empty() {
                        egui::CollapsingHeader::new(name)
                            .id_salt(("trial-verify", name))
                            .show(ui, |ui| {
                                ui.add(Label::new(RichText::new(tail).monospace()).wrap());
                            });
                    }
                }
            }
            None => {
                ui.label(muted("No verify command ran."));
            }
        }
    }
    section(ui, "Checks");
    match summary
        .reported
        .as_ref()
        .and_then(|reported| reported.checks.as_ref())
    {
        Some(checks) => {
            let total = checks.passed + checks.failed + checks.indeterminate;
            let mut text = format!("{} of {total} checks passed", checks.passed);
            if checks.failed > 0 {
                text.push_str(&format!(" · {} failed", checks.failed));
            }
            if checks.indeterminate > 0 {
                text.push_str(&format!(" · {} undecided", checks.indeterminate));
            }
            ui.label(text);
            if !checks.replay_valid {
                ui.colored_label(palette().WARNING_FG, "The replay was not valid.");
            }
        }
        None => {
            ui.label(muted("Graded when the report is made."));
        }
    }
    section(ui, "Changed files");
    artifact_problem(ui, "Diff", summary.diff_problem);
    if summary.diff == ArtifactPresence::Missing {
        ui.label(muted("The diff was not recorded."));
    } else if summary.diff == ArtifactPresence::Present
        && summary.changed_files.is_empty()
        && summary.changed_files_omitted == 0
        && summary.changed_files_complete
    {
        ui.label(muted("No files changed."));
    }
    for file in &summary.changed_files {
        ui.add(Label::new(RichText::new(change_text(file)).monospace()).wrap());
        if !file.path_exact {
            ui.label(muted(
                "The path above is the start of the diff's header line.",
            ));
        }
    }
    if summary.changed_files_omitted > 0 {
        ui.label(muted(format!(
            "{} more files not listed",
            summary.changed_files_omitted
        )));
    }
    if summary.diff == ArtifactPresence::Present && !summary.changed_files_complete {
        ui.label(muted("The list may be partial."));
    }
    if let Some(result) = &summary.result {
        section(ui, "Blocked and pushed");
        if result.denied.is_empty() && result.denied_omitted == 0 {
            ui.label("Blocked: none");
        } else {
            ui.label(format!(
                "Blocked: {} requests",
                result.denied.len() as u64 + u64::from(result.denied_omitted)
            ));
            for denied in &result.denied {
                ui.add(
                    Label::new(
                        RichText::new(format!(
                            "{}: {} — {}",
                            denied.tool, denied.input, denied.reason
                        ))
                        .monospace(),
                    )
                    .wrap(),
                );
            }
        }
        if result.pushed.is_empty() && result.pushed_omitted == 0 {
            ui.label("Pushed: none");
        } else {
            ui.label(format!(
                "Pushed: {}{}",
                result.pushed.join(", "),
                if result.pushed_omitted > 0 {
                    format!(" and {} more", result.pushed_omitted)
                } else {
                    String::new()
                }
            ));
        }
    }
    if let Some(reported) = &summary.reported {
        section(ui, "Outside resources");
        if reported.external_dependencies.is_empty() && reported.external_omitted == 0 {
            ui.label("None found");
        }
        for dependency in &reported.external_dependencies {
            ui.label(dependency);
        }
        if reported.external_omitted > 0 {
            ui.label(muted(format!(
                "{} more not listed",
                reported.external_omitted
            )));
        }
    }
    artifact_problem(ui, "Report", summary.report_problem);
    ui.add_space(SP_2);
    if summary.reported.is_some() {
        if ui
            .link("Open the report — the comparison with the other configuration")
            .clicked()
        {
            action = Some(SummaryAction::OpenReport);
        }
    } else {
        ui.label(muted(
            "The comparison appears in the thread's report when all trials end.",
        ));
    }
    action
}

// ---- the conversation of one trial -------------------------------------------------------------

/// One row of a conversation as it is drawn: the entries of one row joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptRow {
    /// The row's first event: its identity.
    pub row: u64,
    pub kind: EvaluationTranscriptKind,
    pub final_result: bool,
    pub tool: Option<String>,
    pub text: String,
    /// What the user answered, and to which question.
    pub answer_heading: Option<String>,
    /// Bytes of the row that are not shown.
    pub cut_bytes: u64,
    /// The row began before the first entry held: its start is not in the window.
    pub begins_earlier: bool,
}

/// One row of the conversation, read only: nothing here replies to or approves anything.
pub fn transcript_row(ui: &mut Ui, row: &TranscriptRow) -> Response {
    let palette = palette();
    let response = ui
        .vertical(|ui| {
            match row.kind {
                EvaluationTranscriptKind::Tool => {
                    let name = row.tool.as_deref().unwrap_or("tool");
                    ui.add(
                        Label::new(
                            RichText::new(format!("{name} · {}", row.text))
                                .monospace()
                                .color(palette.TEXT_MUTED),
                        )
                        .wrap(),
                    );
                }
                kind => {
                    let who = match (kind, row.final_result, &row.answer_heading) {
                        (_, _, Some(heading)) => format!("Answer · {heading}"),
                        (EvaluationTranscriptKind::User, _, None) => "User".to_owned(),
                        (_, true, None) => "Final report".to_owned(),
                        _ => "Assistant".to_owned(),
                    };
                    ui.label(muted(who).strong());
                    if row.begins_earlier {
                        ui.label(muted(
                            "… continues a message that begins before this window",
                        ));
                    }
                    ui.add(Label::new(row.text.as_str()).wrap());
                }
            }
            if row.cut_bytes > 0 {
                ui.label(muted(format!(
                    "… {} more bytes of this message are not shown",
                    row.cut_bytes
                )));
            }
        })
        .response;
    ui.add_space(SP_1);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_durations_read_short() {
        assert_eq!(format_tokens(812), "812");
        assert_eq!(format_tokens(4_200), "4.2k");
        assert_eq!(format_tokens(182_000), "182k");
        assert_eq!(format_tokens(1_300_000), "1.3M");
        assert_eq!(format_duration(41_000), "41s");
        assert_eq!(format_duration(372_000), "6m 12s");
        assert_eq!(format_duration(3_780_000), "1h 03m");
    }

    #[test]
    fn a_trial_is_told_by_its_own_word_until_it_has_a_result() {
        use EvaluationRunStatus::{Completed, Failed, Incomplete, PrepareFailed};
        use EvaluationTrialState as S;
        assert_eq!(trial_state_word(S::Running, None), "Running");
        assert_eq!(trial_state_word(S::Queued, None), "Queued");
        assert_eq!(trial_state_word(S::Finished, Some(Completed)), "Completed");
        assert_eq!(
            trial_state_word(S::Finished, Some(Incomplete)),
            "Incomplete"
        );
        assert_eq!(trial_state_word(S::Failed, Some(Failed)), "Failed");
        assert_eq!(
            trial_state_word(S::Failed, Some(PrepareFailed)),
            "Prepare failed"
        );
        assert_eq!(trial_state_word(S::Interrupted, None), "Interrupted");
        assert_eq!(trial_state_word(S::Unverified, None), "Unverified");
    }

    #[test]
    fn every_notice_has_one_word_and_only_a_found_run_opens() {
        let delivered = |thread| EvaluationGroupNotice::Delivered {
            run: "run-1".into(),
            thread,
        };
        let found = notice_badge_of(
            &delivered(EvaluationNoticeThread::Found {
                thread: workbench_protocol::ids::ThreadId::new("t").unwrap(),
            }),
            Some("Evaluator"),
            true,
        );
        assert_eq!(
            (found.word, found.opens_run, found.warn),
            ("Notified", true, false)
        );
        assert_eq!(found.lines[0], "Notified Evaluator");
        let unloaded = notice_badge_of(
            &delivered(EvaluationNoticeThread::Found {
                thread: workbench_protocol::ids::ThreadId::new("t").unwrap(),
            }),
            None,
            false,
        );
        assert!(!unloaded.opens_run);
        assert!(unloaded.lines[0].contains("not loaded"));
        let not_recorded =
            notice_badge_of(&delivered(EvaluationNoticeThread::NotRecorded), None, true);
        let unavailable =
            notice_badge_of(&delivered(EvaluationNoticeThread::Unavailable), None, true);
        assert!(!not_recorded.opens_run && !unavailable.opens_run);
        assert!(not_recorded.lines[0].contains("no longer recorded"));
        assert!(!unavailable.lines[0].contains("no longer recorded"));
        assert!(unavailable.lines[0].contains("run-1"));
        let stopped = notice_badge_of(&EvaluationGroupNotice::HostStopped, None, true);
        assert_eq!((stopped.word, stopped.warn), ("Not notified", true));
        let refused = notice_badge_of(
            &EvaluationGroupNotice::NotDelivered {
                reason: "the run ended".into(),
            },
            None,
            true,
        );
        assert_eq!(refused.lines[0], "the run ended");
        assert!(refused.lines[1].contains("report"));
        let unreadable = notice_badge_of(
            &EvaluationGroupNotice::Unrecognized { text: "?".into() },
            None,
            true,
        );
        assert_eq!(unreadable.word, "Notice unreadable");
    }
}
