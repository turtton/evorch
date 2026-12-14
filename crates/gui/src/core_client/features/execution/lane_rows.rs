//! The lanes' part of the Agents list: the subagents, at any depth, under the current root of
//! each open lane the thread manages, one row each. A row names the subagent, says what it is
//! doing and which lane it belongs to, and leads to that lane thread; it has no Stop, which is
//! the lane thread's.
use std::collections::BTreeMap;

use workbench_protocol::ids::RunId;
use workbench_protocol::views::{RunPhase, RunWaitingKind};

use crate::core_client::subagent_panes::scope::{AgentsAction, LaneRow, ListView, role_name};
use crate::panes::phase_glyph::Glyph;
use crate::panes::run_card_widgets::{
    RunCardHeader, RunMark, StatusTone, role_label, run_card, run_card_header,
};
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::{ThreadRunPhase, palette, phase_color, phase_hint, phase_label};
use crate::theme::widgets::{accessible, ghost, icon_text};

const OPEN_HINT: &str = "Open the lane thread this subagent belongs to";

/// What a subagent is doing, in a few words: the phase, and for a wait the reason the core
/// gave.
fn status(row: &LaneRow) -> String {
    match (row.phase, row.waiting_kind) {
        (RunPhase::WaitingForUser, Some(RunWaitingKind::TurnCompleted)) => {
            "Waiting for next input".to_owned()
        }
        (RunPhase::WaitingForUser, Some(RunWaitingKind::BlockingQuestions)) => {
            "Waiting for an answer".to_owned()
        }
        _ => phase_label(row.shown).to_owned(),
    }
}

fn mark(shown: ThreadRunPhase) -> RunMark<'static> {
    match Glyph::of(shown) {
        Some(glyph) => RunMark::Glyph {
            glyph,
            color: phase_color(shown),
            hint: phase_hint(shown),
        },
        None => RunMark::Dot {
            color: phase_color(shown),
            active: shown == ThreadRunPhase::Running,
        },
    }
}

/// One row of a subagent under a lane's root: returns what was pressed.
fn row(ui: &mut egui::Ui, row: &LaneRow, name: &str) -> Option<AgentsAction> {
    let status = format!(
        "{} · {}",
        role_label(role_name(row.role), None),
        status(row)
    );
    let header = RunCardHeader {
        run_id: row.run.as_str(),
        name,
        drill_hint: Some(OPEN_HINT),
        mark: mark(row.shown),
        status: &status,
        status_tone: if row.shown.needs_user() {
            StatusTone::Attention
        } else {
            StatusTone::Muted
        },
        status_hover: None,
        model: "",
        model_hover: None,
    };
    let open = AgentsAction::OpenLane {
        project: row.project.clone(),
        thread: row.thread.clone(),
    };
    run_card(ui, row.run.as_str(), |ui| {
        let mut action = run_card_header(ui, &header).then(|| open.clone());
        ui.horizontal_wrapped(|ui| {
            if ui
                .add(ghost(muted(format!("Lane · {}", row.lane))))
                .on_hover_text(OPEN_HINT)
                .clicked()
            {
                action = Some(open.clone());
            }
        });
        action
    })
}

/// The row of one subagent under a lane. A run is named as the core named it (`names`), and by
/// its id until then. Returns what was pressed.
pub(super) fn draw_row(
    ui: &mut egui::Ui,
    agent: &LaneRow,
    names: &BTreeMap<RunId, String>,
) -> Option<AgentsAction> {
    let name = names
        .get(&agent.run)
        .map_or(agent.run.as_str(), String::as_str);
    row(ui, agent, name)
}

/// A small warning-colored retry icon that tells `why` on hover; `label` is its accessible name.
/// Returns whether it was pressed.
fn retry_icon(ui: &mut egui::Ui, why: &str, label: &str) -> bool {
    let response = ui.add(ghost(
        icon_text(icons::ARROW_CLOCKWISE).color(palette().WARNING_FG),
    ));
    accessible(&response, label);
    response.on_hover_text(format!("{why}\n{label}")).clicked()
}

/// Above the list, where its incompleteness is seen without scrolling: one small retry icon for
/// each part that could not be read, the runs (`runs_failed`) and the lanes of `lanes` when it
/// is given. Nothing is drawn when all was read. Returns whether the runs' icon was pressed, and
/// what the lanes' was.
pub(super) fn draw_failures(
    ui: &mut egui::Ui,
    runs_failed: bool,
    lanes: Option<&ListView>,
) -> (bool, Option<AgentsAction>) {
    let lanes_failed = lanes.map_or(0, |view| view.failed.len());
    if !runs_failed && lanes_failed == 0 {
        return (false, None);
    }
    let mut retry_runs = false;
    let mut action = None;
    ui.horizontal(|ui| {
        if runs_failed {
            retry_runs = retry_icon(ui, "Could not load runs.", "Retry loading runs");
        }
        if lanes_failed > 0 {
            let noun = if lanes_failed == 1 { "lane" } else { "lanes" };
            let why = format!("Could not read {lanes_failed} {noun}.");
            if retry_icon(ui, &why, "Retry loading lanes") {
                action = Some(AgentsAction::RetryLanes);
            }
        }
    });
    (retry_runs, action)
}

/// What is left unread of the lanes in `view`, once after the rows.
pub(super) fn draw_status(ui: &mut egui::Ui, view: &ListView) {
    if view.reading > 0 {
        let noun = if view.reading == 1 { "lane" } else { "lanes" };
        ui.label(muted(format!("Reading {} {noun}…", view.reading)));
    }
    if view.rows.is_empty() && view.reading == 0 && view.failed.is_empty() {
        ui.label(muted("No agents under open lanes"));
    }
}

/// The rows of the subagents under the lanes in `view`, and what is left unread of the lanes.
/// Returns what was pressed.
pub(super) fn draw(
    ui: &mut egui::Ui,
    view: &ListView,
    names: &BTreeMap<RunId, String>,
) -> Option<AgentsAction> {
    let mut action = None;
    for agent in &view.rows {
        if let Some(pressed) = draw_row(ui, agent, names) {
            action = Some(pressed);
        }
    }
    draw_status(ui, view);
    action
}
